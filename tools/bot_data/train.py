"""Train the bot's play model on dataset.py's examples; export it for the server.

The network reads the situation (dataset.FEATURES floats) and gives:
  move  a mixture of K_MOVE Gaussians over where the player is 0.5 s and 1.0 s
        on (6 numbers): a mixture so the bot commits to one choice (left or right
        round a defender) instead of averaging them into the middle;
  rel   the chance a player holding the disc lets go within 0.3 s;
  relv  a mixture of K_REL Gaussians over the throw's velocity.
Matches are split 90/10: the report is on matches the model never saw.

Usage: python train.py <dataset.npz> <out dir> [--epochs N]
Writes <out>/bot_model.bin (read by src/engine/bot_model.rs) and report.json.
"""

import json
import math
import os
import struct
import sys

import numpy as np
import torch
import torch.nn as nn
import torch.nn.functional as F

K_MOVE, K_REL = 8, 4
WIDTH = 512
MOVE_SCALE = 10.0   # metres; targets are divided by this
REL_SCALE = 10.0    # m/s


class Net(nn.Module):
    def __init__(self, n_in):
        super().__init__()
        self.trunk = nn.ModuleList([nn.Linear(n_in, WIDTH), nn.Linear(WIDTH, WIDTH), nn.Linear(WIDTH, WIDTH // 2)])
        self.norms = nn.ModuleList([nn.LayerNorm(WIDTH), nn.LayerNorm(WIDTH), nn.LayerNorm(WIDTH // 2)])
        self.move = nn.Linear(WIDTH // 2, K_MOVE * 13)
        self.rel = nn.Linear(WIDTH // 2, 1)
        self.relv = nn.Linear(WIDTH // 2, K_REL * 7)

    def forward(self, x):
        for lin, norm in zip(self.trunk, self.norms):
            x = F.gelu(norm(lin(x)), approximate="tanh")
        return self.move(x), self.rel(x)[:, 0], self.relv(x)


def mixture(out, k, d):
    logit = out[:, :k]
    mean = out[:, k:k + k * d].reshape(-1, k, d)
    logstd = out[:, k + k * d:].reshape(-1, k, d).clamp(-5, 2)
    return logit, mean, logstd


def mix_nll(out, y, k, d):
    logit, mean, logstd = mixture(out, k, d)
    z = (y[:, None, :] - mean) / logstd.exp()
    comp = -0.5 * (z * z).sum(-1) - logstd.sum(-1) - 0.5 * d * math.log(2 * math.pi)
    return -(torch.logsumexp(F.log_softmax(logit, -1) + comp, -1))


def best_mean(out, k, d):
    logit, mean, _ = mixture(out, k, d)
    return mean[torch.arange(len(mean)), logit.argmax(-1)]


def export(net, path, n_in):
    """Layers in order: u32 rows, u32 cols, f32 weights (row-major, rows = outputs), f32 bias;
    each trunk layer is followed by its LayerNorm (u32 n, f32 gamma, f32 beta)."""
    with open(path, "wb") as f:
        f.write(b"EBOT")
        f.write(struct.pack("<6I", 1, n_in, WIDTH, K_MOVE, K_REL, 0))
        f.write(struct.pack("<2f", MOVE_SCALE, REL_SCALE))
        def lin(l):
            w = l.weight.detach().cpu().float().numpy()
            f.write(struct.pack("<2I", *w.shape))
            f.write(w.astype("<f4").tobytes())
            f.write(l.bias.detach().cpu().float().numpy().astype("<f4").tobytes())
        for l, n in zip(net.trunk, net.norms):
            lin(l)
            f.write(struct.pack("<I", n.weight.shape[0]))
            f.write(n.weight.detach().cpu().float().numpy().astype("<f4").tobytes())
            f.write(n.bias.detach().cpu().float().numpy().astype("<f4").tobytes())
        lin(net.move)
        lin(net.rel)
        lin(net.relv)


def auc(score, label):
    order = np.argsort(score)
    label = label[order]
    pos = label.sum()
    neg = len(label) - pos
    if pos == 0 or neg == 0:
        return float("nan")
    ranks = np.arange(1, len(label) + 1)
    return float((ranks[label].sum() - pos * (pos + 1) / 2) / (pos * neg))


def main():
    src, out_dir, *rest = sys.argv[1:]
    epochs = int(rest[rest.index("--epochs") + 1]) if "--epochs" in rest else 6
    os.makedirs(out_dir, exist_ok=True)
    d = np.load(src)
    x = np.nan_to_num(d["x"].astype(np.float32)).clip(-8, 8)
    move = (d["move"].astype(np.float32) / MOVE_SCALE).clip(-4, 4)
    rel, hold = d["rel"], d["hold"]
    relv = d["relv"].astype(np.float32) / REL_SCALE
    m = d["match"]
    rng = np.random.default_rng(7)
    matches = np.unique(m)
    val_matches = set(rng.choice(matches, max(1, len(matches) // 10), replace=False).tolist())
    val = np.isin(m, list(val_matches))
    tr = ~val & np.isfinite(move).all(1)
    print(f"{len(x)} examples, {tr.sum()} train, {val.sum()} held-out ({len(val_matches)} matches)", flush=True)

    dev = "cuda" if torch.cuda.is_available() else "cpu"
    X = torch.tensor(x, device=dev)
    MV = torch.tensor(np.nan_to_num(move), device=dev)
    REL = torch.tensor(rel, device=dev)
    HOLD = torch.tensor(hold, device=dev)
    RV = torch.tensor(relv, device=dev)
    tr_idx = torch.tensor(np.flatnonzero(tr), device=dev)
    va_idx = torch.tensor(np.flatnonzero(val), device=dev)
    # Throws are rare (about 1 in 5 frames held, 1 in 100 overall): weigh them up.
    pos_w = float((~rel[hold]).sum() / max(1, rel[hold].sum()))

    net = Net(x.shape[1]).to(dev)
    opt = torch.optim.AdamW(net.parameters(), lr=1e-3, weight_decay=1e-4)
    batch = 4096
    steps = epochs * (len(tr_idx) // batch)
    sched = torch.optim.lr_scheduler.OneCycleLR(opt, max_lr=1e-3, total_steps=steps, pct_start=0.05)

    def losses(idx):
        mo, ro, vo = net(X[idx])
        lm = mix_nll(mo, MV[idx], K_MOVE, 6).mean()
        h = HOLD[idx]
        lr = F.binary_cross_entropy_with_logits(ro[h], REL[idx][h].float(), pos_weight=torch.tensor(pos_w, device=dev)) if h.any() else mo.sum() * 0
        r = REL[idx]
        lv = mix_nll(vo[r], RV[idx][r], K_REL, 3).mean() if r.any() else mo.sum() * 0
        return lm, lr, lv

    step = 0
    for ep in range(epochs):
        net.train()
        perm = tr_idx[torch.randperm(len(tr_idx), device=dev)]
        tot = np.zeros(3)
        for b in range(len(perm) // batch):
            idx = perm[b * batch:(b + 1) * batch]
            lm, lr, lv = losses(idx)
            loss = lm + 0.5 * lr + 0.5 * lv
            opt.zero_grad(set_to_none=True)
            loss.backward()
            nn.utils.clip_grad_norm_(net.parameters(), 1.0)
            opt.step()
            sched.step()
            step += 1
            tot += [lm.item(), lr.item(), lv.item()]
        n = len(perm) // batch
        print(f"epoch {ep + 1}: move {tot[0] / n:.3f} release {tot[1] / n:.3f} throw {tot[2] / n:.3f}", flush=True)

    # Held-out report.
    net.eval()
    mo_all, ro_all, vo_all = [], [], []
    with torch.no_grad():
        for b in range(0, len(va_idx), 65536):
            mo, ro, vo = net(X[va_idx[b:b + 65536]])
            mo_all.append(best_mean(mo, K_MOVE, 6).cpu())
            ro_all.append(ro.cpu())
            vo_all.append(best_mean(vo, K_REL, 3).cpu())
    pred = torch.cat(mo_all).numpy() * MOVE_SCALE
    vi = va_idx.cpu().numpy()
    truth = move[vi] * MOVE_SCALE
    ok = np.isfinite(truth).all(1)
    velo = x[vi, 3:6] * 5.0
    err = lambda p, t: float(np.median(np.linalg.norm(p - t, axis=1)))
    rep = {
        "examples": int(len(x)), "held_out": int(len(vi)),
        "move_1s_median_error_m": err(pred[ok, 3:6], truth[ok, 3:6]),
        "drift_1s_median_error_m": err(velo[ok] * 1.0, truth[ok, 3:6]),
        "move_05s_median_error_m": err(pred[ok, 0:3], truth[ok, 0:3]),
        "drift_05s_median_error_m": err(velo[ok] * 0.5, truth[ok, 0:3]),
        "release_auc": auc(torch.cat(ro_all).numpy()[hold[vi]], rel[vi][hold[vi]]),
    }
    r = rel[vi]
    if r.any():
        pv = torch.cat(vo_all).numpy()[r] * REL_SCALE
        tv = relv[vi][r] * REL_SCALE
        cos = (pv * tv).sum(1) / (np.linalg.norm(pv, axis=1) * np.linalg.norm(tv, axis=1) + 1e-6)
        rep["throw_dir_median_deg"] = float(np.degrees(np.median(np.arccos(cos.clip(-1, 1)))))
        rep["throw_speed_median_error"] = float(np.median(np.abs(np.linalg.norm(pv, axis=1) - np.linalg.norm(tv, axis=1))))
    print(json.dumps(rep, indent=1))
    json.dump(rep, open(os.path.join(out_dir, "report.json"), "w"), indent=1)
    torch.save(net.state_dict(), os.path.join(out_dir, "bot_model.pt"))
    export(net, os.path.join(out_dir, "bot_model.bin"), x.shape[1])


if __name__ == "__main__":
    main()
