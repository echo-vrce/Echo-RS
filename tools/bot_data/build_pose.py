"""30 Hz frames (extract.py --rate 30) -> the bots' motion library (bot_pose.bin).

The bots' heads, bodies and hands play back real players' movement. The library
is 2 s clips of real players, cut around throws (the arm swing), catches (the
reach) and plain play. Every frame is kept relative to where the head faces
(its yaw), so a clip fits any bot facing any way.

Each frame has
  pose (22): head rotation, body basis, left and right hand rotations
             (quaternions, the head's yaw taken out), hand offsets from the head
  key  (KEY): what the bot is matched on (see KEY_DOC; bot_pose.rs builds the same)
  flags: bit0 a clip may start here, bit1 the disc leaves the hand here,
         bit2 the disc is caught here, bits 3-4 the hand holding the disc (1 left, 2 right)

Usage: python build_pose.py <30 Hz frames dir> <out bot_pose.bin> [--clips N]
"""

import glob
import struct
import sys

import numpy as np

RATE = 30
CLIP = 60            # 2 s
TAIL = 15            # the last 0.5 s of a clip only plays out
AHEAD = 9            # 0.3 s: the velocity it is about to have
SOON = 0.5           # s: how far ahead a throw or catch shows in the key
KEY_DOC = ["vel x", "vel y", "vel z", "vel+0.3s x", "y", "z", "holding", "disc x", "y", "z", "throw soon", "catch soon",
           "l hand x", "y", "z", "r hand x", "y", "z", "yaw rate"]
KEY = len(KEY_DOC)
PLAYING = (6, 11)


def qnorm(q):
    return q / np.maximum(np.linalg.norm(q, axis=-1, keepdims=True), 1e-6)


def qmul(a, b):
    ax, ay, az, aw = np.moveaxis(a, -1, 0)
    bx, by, bz, bw = np.moveaxis(b, -1, 0)
    return np.stack([aw * bx + ax * bw + ay * bz - az * by, aw * by - ax * bz + ay * bw + az * bx,
                     aw * bz + ax * by - ay * bx + az * bw, aw * bw - ax * bx - ay * by - az * bz], -1)


def yaw_of(q):
    x, y, z, w = np.moveaxis(q, -1, 0)
    fx, fz = 2 * (x * z + w * y), 1 - 2 * (x * x + y * y)
    return np.arctan2(fx, fz)


def yaw_q(yaw):
    return np.stack([np.zeros_like(yaw), np.sin(yaw / 2), np.zeros_like(yaw), np.cos(yaw / 2)], -1)


def unyaw(v, yaw):
    """v turned by -yaw about y (into the head's yaw frame)."""
    c, s = np.cos(-yaw), np.sin(-yaw)
    return np.stack([v[..., 0] * c + v[..., 2] * s, v[..., 1], -v[..., 0] * s + v[..., 2] * c], -1)


def player_frames(d, j, holder, slot):
    """Pose, key and flags for player j at every frame (NaN where unusable)."""
    ori = qnorm(d["ori"][:, j].astype(np.float64))
    yaw = yaw_of(ori)
    inv = yaw_q(-yaw)
    pose = np.concatenate([
        qnorm(qmul(inv, ori)), qnorm(qmul(inv, qnorm(d["hmd"][:, j].astype(np.float64)))),
        qnorm(qmul(inv, qnorm(d["lq"][:, j].astype(np.float64)))), qnorm(qmul(inv, qnorm(d["rq"][:, j].astype(np.float64)))),
        unyaw(d["loff"][:, j].astype(np.float64), yaw), unyaw(d["roff"][:, j].astype(np.float64), yaw)], -1)
    F = len(yaw)
    vel = d["vel"][:, j].astype(np.float64)
    head = d["head"][:, j].astype(np.float64)
    disc = d["disc"][:, 0:3].astype(np.float64)
    mine = holder == j
    key = np.zeros((F, KEY))
    key[:, 0:3] = unyaw(vel, yaw) / 5
    fut = np.roll(vel, -AHEAD, 0)
    key[:, 3:6] = unyaw(fut, yaw) / 5
    key[:, 6] = mine
    rel = unyaw(disc - head, yaw) / 3
    n = np.linalg.norm(rel, axis=1, keepdims=True)
    key[:, 7:10] = np.where(n > 1, rel / np.maximum(n, 1e-6), rel)
    # Throws and catches: when the disc leaves this player's hand, when it arrives.
    thrown = np.zeros(F, bool)
    caught = np.zeros(F, bool)
    thrown[:-1] = mine[:-1] & ~mine[1:] & (d["disc"][1:, 6] < 0.5) & (d["owner"][1:] == slot)
    caught[1:] = ~mine[:-1] & mine[1:]
    def soon(ev):
        out = np.zeros(F)
        nxt = np.full(F, np.inf)
        t = np.inf
        for f in range(F - 1, -1, -1):
            if ev[f]:
                t = f
            nxt[f] = t - f
        sec = nxt / RATE
        out = np.where(sec <= SOON, 1 - sec / SOON, 0)
        return out
    key[:, 10] = soon(thrown)
    key[:, 11] = soon(caught)
    key[:, 12:18] = pose[:, 16:22]
    dyaw = np.angle(np.exp(1j * (np.roll(yaw, -1) - yaw))) * RATE
    key[:, 18] = dyaw / 5
    # Which hand has the disc.
    lpos = head + d["loff"][:, j].astype(np.float64)
    rpos = head + d["roff"][:, j].astype(np.float64)
    hand = np.where(np.linalg.norm(disc - lpos, axis=1) < np.linalg.norm(disc - rpos, axis=1), 1, 2) * mine
    usable = d["ok"][:, j] & np.isin(d["phase"], PLAYING) & np.isfinite(pose).all(1) & np.isfinite(key).all(1)
    usable &= np.linalg.norm(vel, axis=1) < 25  # no respawns or teleports
    return pose, key, thrown, caught, hand, usable


def main():
    src, out, *rest = sys.argv[1:]
    want = int(rest[rest.index("--clips") + 1]) if "--clips" in rest else 1800
    rng = np.random.default_rng(3)
    clips = {"throw": [], "catch": [], "play": []}
    for path in sorted(glob.glob(src + "/*.npz")):
        d = np.load(path)
        if "ori" not in d.files:
            continue
        held = d["disc"][:, 6] > 0.5
        slots = [int(s) for s in d["slots"]]
        holder = np.array([slots.index(int(o)) if h and int(o) in slots else -1 for h, o in zip(held, d["owner"])])
        for j in range(len(slots)):
            pose, key, thrown, caught, hand, usable = player_frames(d, j, holder, slots[j])
            F = len(usable)
            # A clip is good if all of its frames are usable.
            run = np.zeros(F + 1, int)
            for f in range(F - 1, -1, -1):
                run[f] = run[f + 1] + 1 if usable[f] else 0
            def take(kind, start):
                if 0 <= start and start + CLIP <= F and run[start] >= CLIP:
                    clips[kind].append((pose[start:start + CLIP], key[start:start + CLIP], thrown[start:start + CLIP],
                                        caught[start:start + CLIP], hand[start:start + CLIP]))
            for f in np.flatnonzero(thrown):
                take("throw", f - int(1.3 * RATE))
            for f in np.flatnonzero(caught):
                take("catch", f - int(1.0 * RATE))
            for f in rng.choice(F, size=max(1, F // 300), replace=False):
                take("play", int(f))
    per = want // 3
    chosen = []
    for kind, v in clips.items():
        print(kind, len(v), "clips found", flush=True)
        idx = rng.choice(len(v), size=min(per, len(v)), replace=False)
        chosen += [v[i] for i in idx]
    pose = np.concatenate([c[0] for c in chosen])
    key = np.concatenate([c[1] for c in chosen])
    flags = np.zeros(len(pose), np.uint8)
    for n, c in enumerate(chosen):
        a = n * CLIP
        flags[a:a + CLIP - TAIL] |= 1
        flags[a:a + CLIP] |= c[2].astype(np.uint8) << 1
        flags[a:a + CLIP] |= c[3].astype(np.uint8) << 2
        flags[a:a + CLIP] |= c[4].astype(np.uint8) << 3
    # i16: quaternions / 32767, offsets / 16384 (±2 m), keys / 8192 (±4).
    ps = np.array([32767.0] * 16 + [16384.0] * 6)
    ks = np.full(KEY, 8192.0)
    pq = np.clip(np.round(pose * ps), -32767, 32767).astype("<i2")
    kq = np.clip(np.round(key * ks), -32767, 32767).astype("<i2")
    with open(out, "wb") as f:
        f.write(b"EPOS")
        f.write(struct.pack("<5I", 1, len(pose), 22, KEY, CLIP))
        f.write(ps.astype("<f4").tobytes())
        f.write(ks.astype("<f4").tobytes())
        f.write(pq.tobytes())
        f.write(kq.tobytes())
        f.write(flags.tobytes())
    print(len(chosen), "clips,", len(pose), "frames ->", out)


if __name__ == "__main__":
    main()
