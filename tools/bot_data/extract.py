"""Arena recordings (.echodemo, EchoReplay) -> frames the bot model learns from.

For each public or private arena match: EchoReplay's `echodemo rows` gives every
player record (head and hand rotations, hand offsets, velocity, triggers), every
body record (each player's head position and velocity, and the disc's: position,
velocity, sender, whether it is in a hand) and the game state (phase, scores).
They are sampled on a common clock at RATE Hz (the last value seen, if it is at
most MAX_AGE old) and written as one .npz per match:

  t        (F,)        seconds from the match's first sample
  phase    (F,)  i8    game state phase (6: play)
  disc     (F, 7) f32  x y z vx vy vz, in_hand (1) / free (0)
  owner    (F,)  i16   slot sending the disc (-1: the server, or nobody)
  slots    (P,)  i16   the players' slots; team (P,) i8: 0 blue, 1 orange
  ok       (F, P) bool the player was seen at this frame
  head     (F, P, 3)   head position (the body record)      f16
  vel      (F, P, 3)   body velocity                         f16
  ori      (F, P, 4)   head rotation (the body record)       f16
  hmd      (F, P, 4)   body basis quaternion (x y z w)       f16
  lq, rq   (F, P, 4)   hand rotations                        f16
  loff, roff (F, P, 3) hand offsets from the head (world)    f16
  trig     (F, P, 2)   trigger pulls                         f16

Usage: python extract.py <echodemo.exe> <out dir> <file.echodemo>... (or a
list file with -l). Names never leave the tool: rows are read pseudonymised and
only slots and teams are kept.
"""

import os
from array import array
import subprocess
import sys

import numpy as np

RATE = 10.0  # --rate N to change
MAX_AGE = 0.25
ARENA_LEVEL = 6300205991959903307


def rows(tool, path, what, cols):
    """Stream one table, keeping only `cols` (by header name) as strings per row.
    Streamed so a long match never sits in memory as text."""
    proc = subprocess.Popen([tool, "rows", path, "--what", what, "--pseudonymise"], stdout=subprocess.PIPE, text=True, bufsize=1 << 20)
    out = []
    idx = None
    for line in proc.stdout:
        if idx is None:
            if line.startswith("chapter,") or line.startswith("index,"):
                head = line.rstrip("\n").split(",")
                idx = [head.index(c) for c in cols]
            continue
        f = line.rstrip("\n").split(",")
        out.append(tuple(f[i] for i in idx))
    proc.wait()
    return out


def h(x):
    return int(x, 16) if x.startswith("0x") else int(x)


def sample(times, values, grid):
    """For each grid time: the last value at or before it (no older than MAX_AGE)."""
    if len(times) == 0:
        return np.zeros((len(grid),) + values.shape[1:], values.dtype), np.zeros(len(grid), bool)
    order = np.argsort(times, kind="stable")
    times, values = times[order], values[order]
    i = np.searchsorted(times, grid, side="right") - 1
    ok = i >= 0
    i = np.clip(i, 0, len(times) - 1)
    ok &= (grid - times[i]) <= MAX_AGE
    return values[i], ok


def extract(tool, path, out_dir):
    name = os.path.splitext(os.path.basename(path))[0]
    dest = os.path.join(out_dir, name + ".npz")
    if os.path.exists(dest):
        return "kept"
    roster = rows(tool, path, "roster", ["userSlot", "generation", "team"])
    team_of = {}
    for slot, gen, t in roster:
        if int(t) in (0, 1):
            team_of[(int(slot), int(gen))] = int(t)
    if not team_of:
        return "no teams"
    pcols = ["tUs", "slot", "gen", "hmdX", "hmdY", "hmdZ", "hmdW", "lqX", "lqY", "lqZ", "lqW", "rqX", "rqY", "rqZ", "rqW",
        "lOffX", "lOffY", "lOffZ", "rOffX", "rOffY", "rOffZ", "trigL", "trigR"]
    # Player records, by (slot, generation) on a team: float32 rows as they stream in.
    pr = {}
    for r in rows(tool, path, "player", pcols):
        k = (int(r[1]), int(r[2]))
        if k in team_of:
            pr.setdefault(k, array("d")).extend([int(r[0]) / 1e6] + [float(v) for v in r[3:]])
    # Body records: players' (tag 0, id gen<<16|slot) and the disc's (tag 1).
    bcols = ["tUs", "idTag", "idValue", "owner", "comX", "comY", "comZ", "velX", "velY", "velZ", "bits11", "oriX", "oriY", "oriZ", "oriW"]
    br = {}
    disc = array("d")
    for r in rows(tool, path, "body", bcols):
        tag = int(r[1])
        if tag == 1:
            bits, owner = h(r[10]), h(r[3])
            disc.extend([int(r[0]) / 1e6] + [float(v) for v in r[4:10]] + [1.0 if (bits >> 8) & 0xF == 2 else 0.0, -1 if owner == 0xFFFFFFFF else owner & 0xFFFF])
        elif tag == 0:
            idv = h(r[2])
            k = (idv & 0xFFFF, idv >> 16)
            if k in team_of:
                br.setdefault(k, array("d")).extend([int(r[0]) / 1e6] + [float(v) for v in r[4:10]] + [float(v) for v in r[11:15]])
    states = rows(tool, path, "gamestate", ["tUs", "phase"])
    if not pr or not br:
        return "empty"
    pr = {k: np.frombuffer(v, np.float64).reshape(-1, 21) for k, v in pr.items()}
    br = {k: np.frombuffer(v, np.float64).reshape(-1, 11) for k, v in br.items()}
    disc = np.frombuffer(disc, np.float64).reshape(-1, 9)
    if len(disc) == 0:
        return "no disc"
    keys = sorted(set(pr) & set(br))
    if len(keys) < 2:
        return "too few players"

    t0 = min(pr[k][:, 0].min() for k in keys)
    t1 = max(pr[k][:, 0].max() for k in keys)
    grid = np.arange(t0, t1, 1.0 / RATE)
    F, P = len(grid), len(keys)

    d = disc
    dv, dok = sample(d[:, 0], d[:, 1:8], grid)
    do, _ = sample(d[:, 0], d[:, 8:9], grid)
    dv[~dok] = np.nan

    st = [(int(t) / 1e6, int(ph)) for t, ph in states if ph]
    if st:
        s = np.array(st, np.float64)
        order = np.argsort(s[:, 0])
        s = s[order]
        i = np.clip(np.searchsorted(s[:, 0], grid, side="right") - 1, 0, len(s) - 1)
        phase = s[i, 1].astype(np.int8)
    else:
        phase = np.full(F, -1, np.int8)

    ok = np.zeros((F, P), bool)
    arr = {n: np.zeros((F, P, w), np.float16) for n, w in [("head", 3), ("vel", 3), ("ori", 4), ("hmd", 4), ("lq", 4), ("rq", 4), ("loff", 3), ("roff", 3), ("trig", 2)]}
    for j, k in enumerate(keys):
        p = pr[k]
        b = br[k]
        pv, pok = sample(p[:, 0], p[:, 1:], grid)
        bv, bok = sample(b[:, 0], b[:, 1:], grid)
        ok[:, j] = pok & bok
        arr["head"][:, j] = bv[:, 0:3]
        arr["vel"][:, j] = bv[:, 3:6]
        arr["ori"][:, j] = bv[:, 6:10]
        arr["hmd"][:, j] = pv[:, 0:4]
        arr["lq"][:, j] = pv[:, 4:8]
        arr["rq"][:, j] = pv[:, 8:12]
        arr["loff"][:, j] = pv[:, 12:15]
        arr["roff"][:, j] = pv[:, 15:18]
        arr["trig"][:, j] = pv[:, 18:20]
    np.savez_compressed(dest, t=(grid - t0).astype(np.float32), phase=phase, disc=dv.astype(np.float32), owner=do[:, 0].astype(np.int16),
        slots=np.array([k[0] for k in keys], np.int16), team=np.array([team_of[k] for k in keys], np.int8), ok=ok, **arr)
    return f"{F} frames, {P} players, {(phase == 6).mean() * 100:.0f}% play"


def main():
    global RATE
    args = sys.argv[1:]
    if "--rate" in args:
        i = args.index("--rate")
        RATE = float(args[i + 1])
        del args[i:i + 2]
    tool, out_dir, *files = args
    if files and files[0] == "-l":
        files = [l.strip() for l in open(files[1]) if l.strip()]
    os.makedirs(out_dir, exist_ok=True)
    for f in files:
        try:
            print(os.path.basename(f), extract(tool, f, out_dir), flush=True)
        except Exception as e:  # one bad file doesn't stop the rest
            print(os.path.basename(f), "failed:", e, flush=True)


if __name__ == "__main__":
    main()
