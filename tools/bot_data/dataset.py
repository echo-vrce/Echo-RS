"""Frames (extract.py) -> training examples for the bot's play model.

Every player at every frame of a round becomes one example: the situation as
that player saw it, from their own team's side (orange is turned 180 degrees
about the vertical axis, so everybody defends -z), and what they did next.

Situation (FEATURES floats, the same layout bot_model.rs builds at run time):
  self pos /30, vel /5                                     6
  disc pos rel /30, vel /5, distance /30                   7
  disc is free / mine / a mate's / an opponent's           4
  round start (in the room or the tube) / playing          2
  how long I have held the disc (s / 3, at most 1)         1
  3 mates by distance:     rel pos /30, vel /5, seen, has disc   8 each
  4 opponents by distance: rel pos /30, vel /5, seen, has disc   8 each
What they did:
  move   (6)  displacement after 0.5 s and 1.0 s (canonical)
  rel    (1)  holding the disc and let it go within 0.3 s
  relv   (3)  the disc's velocity once it left the hand
  hold   (1)  holding the disc now
  catch  (1)  the disc is free now and theirs within 0.3 s

Usage: python dataset.py <frames dir> <out.npz> [--every N]
"""

import glob
import os
import sys

import numpy as np

RATE = 10
H1, H2 = 5, 10          # 0.5 s and 1.0 s ahead
REL_WITHIN = 3          # 0.3 s
MATES, OPPS = 3, 4
FEATURES = 6 + 7 + 4 + 2 + 1 + 8 * (MATES + OPPS)
POS, VEL = 30.0, 5.0
PLAYING = (6, 11)
ROUND_START = 5


def canon(v, orange):
    """Turn orange's view 180 degrees about y."""
    v = v.copy()
    v[..., 0] = np.where(orange, -v[..., 0], v[..., 0])
    v[..., 2] = np.where(orange, -v[..., 2], v[..., 2])
    return v


def match(path, every):
    d = np.load(path)
    phase, disc, owner = d["phase"], d["disc"].astype(np.float32), d["owner"]
    slots, team, ok = d["slots"], d["team"].astype(int), d["ok"]
    head, vel = d["head"].astype(np.float32), d["vel"].astype(np.float32)
    F, P = ok.shape
    live = np.isin(phase, PLAYING) | (phase == ROUND_START)
    held = disc[:, 6] > 0.5
    holder = np.full(F, -1)
    slot_idx = {int(s): j for j, s in enumerate(slots)}
    for f in range(F):
        if held[f] and int(owner[f]) in slot_idx:
            holder[f] = slot_idx[int(owner[f])]
    # How long each player has had the disc in hand, frame by frame.
    held_for = np.zeros((F, P), np.float32)
    for f in range(1, F):
        j = holder[f]
        if j >= 0:
            held_for[f, j] = held_for[f - 1, j] + 1.0 / RATE
    # Idle (AFK, or parked) players: barely moved in the 3 s before and the
    # 3 s after. Bots learn from people playing, so these are left out.
    IDLE_S, IDLE_M = 3 * RATE, 1.0
    idle = np.zeros((F, P), bool)
    for j in range(P):
        h = head[:, j]
        back = np.full(F, np.inf)
        fwd = np.full(F, np.inf)
        back[IDLE_S:] = np.linalg.norm(h[IDLE_S:] - h[:-IDLE_S], axis=1)
        fwd[:-IDLE_S] = back[IDLE_S:]
        idle[:, j] = (back < IDLE_M) & (fwd < IDLE_M)
    X, M, R, RV, HO, CA, W = [], [], [], [], [], [], []
    for f in range(0, F - H2, every):
        if not live[f] or not live[f + H2] or phase[f] != phase[f + H2] or np.isnan(disc[f, 0]):
            continue
        for j in range(P):
            if not (ok[f, j] and ok[f + H1, j] and ok[f + H2, j]) or (idle[f, j] and phase[f] != ROUND_START):
                continue
            o = team[j] == 1
            me = canon(head[f, j], o)
            x = np.zeros(FEATURES, np.float32)
            x[0:3] = me / POS
            x[3:6] = canon(vel[f, j], o) / VEL
            dp = canon(disc[f, 0:3], o) - me
            x[6:9] = dp / POS
            x[9:12] = canon(disc[f, 3:6], o) / VEL
            x[12] = np.linalg.norm(dp) / POS
            h = holder[f]
            x[13 + (0 if h < 0 else 1 if h == j else 2 if team[h] == team[j] else 3)] = 1
            x[17 + (0 if phase[f] == ROUND_START else 1)] = 1
            x[19] = min(1.0, held_for[f, j] / 3.0)
            k = 20
            for side, n in ((True, MATES), (False, OPPS)):
                others = [i for i in range(P) if i != j and ok[f, i] and (team[i] == team[j]) == side]
                others.sort(key=lambda i: np.sum((head[f, i] - head[f, j]) ** 2))
                for i in others[:n]:
                    x[k:k + 3] = (canon(head[f, i], o) - me) / POS
                    x[k + 3:k + 6] = canon(vel[f, i], o) / VEL
                    x[k + 6] = 1
                    x[k + 7] = 1 if h == i else 0
                    k += 8
                k += 8 * (n - len(others[:n]))
            X.append(x)
            M.append(np.concatenate([canon(head[f + H1, j], o) - me, canon(head[f + H2, j], o) - me]))
            mine = h == j
            let_go = False
            rv = np.zeros(3, np.float32)
            if mine:
                for q in range(1, REL_WITHIN + 1):
                    if f + q < F and not held[f + q] and int(owner[f + q]) == int(slots[j]):
                        let_go = True
                        g = min(f + q + 1, F - 1)  # one frame on, the speed the throw left with
                        rv = canon(disc[g, 3:6], o)
                        let_go = bool(np.all(np.isfinite(rv)))  # no speed recorded: not a usable throw
                        rv = np.nan_to_num(rv)
                        break
            R.append(let_go)
            RV.append(rv)
            HO.append(mine)
            CA.append(h < 0 and any(holder[f + q] == j for q in range(1, REL_WITHIN + 1) if f + q < F))
            W.append(phase[f] == ROUND_START)
    if not X:
        return None
    return dict(x=np.array(X, np.float16), move=np.array(M, np.float16), rel=np.array(R), relv=np.array(RV, np.float16),
        hold=np.array(HO), catch=np.array(CA), start=np.array(W))


def main():
    src, out, *rest = sys.argv[1:]
    every = int(rest[rest.index("--every") + 1]) if "--every" in rest else 1
    parts = {k: [] for k in ("x", "move", "rel", "relv", "hold", "catch", "start", "match")}
    files = sorted(glob.glob(os.path.join(src, "*.npz")))
    from multiprocessing import Pool
    from functools import partial
    with Pool(4) as pool:  # 4: each holds a match; more swamps the PC
        made = pool.map(partial(match, every=every), files, chunksize=4)
    for n, m in enumerate(made):
        if m is None:
            continue
        for k, v in m.items():
            parts[k].append(v)
        parts["match"].append(np.full(len(m["x"]), n, np.int32))
    np.savez(out, **{k: np.concatenate(v) for k, v in parts.items()})
    print("done", sum(len(a) for a in parts["x"]), "examples from", len(files), "matches")


if __name__ == "__main__":
    main()
