"""Build a level's SR15NetIdsResponse names from the game's level files.

Usage:
  python -I tools/level_net_ids.py RAD_STORE_DIR MANIFESTS_DIR LEVEL_HEX [KFCLVL] [--merge IDS_HEX --base-handle N --out OUT_HEX]

RAD_STORE_DIR: the folder holding rad_store.py (echoquest-combat tools/boost).
MANIFESTS_DIR: the game's _data/<build>/rad15/win10/manifests.
KFCLVL: an EchoConstruct level (zip: manifest.json + overlay RAD package)
whose overrides replace the stock resources.
With --merge, writes IDS_HEX's entries followed by every name it lacks,
on handles from --base-handle up (how ids_response_045c_xmas.hex was made).

The rule (reproduces native's captures exactly for mpl_lobby_b2, r14_glb_global_mp,
mpl_lobby_b_arena, mpl_arena_a and Gauss):
- Entity table, type 347869ce492dc7da: sections with heads
  [len u64, 0, 1<<32, 0, cap, count]; section 2 holds each entity's name, section 3
  a replacement name (all ones = none).
- Net table, type c29715d62e039402: 32-byte entries [tag, entity name, flags, 0];
  (flags >> 16) & 0xffff is the instance count (0xffff = 1).
- The response lists, in net-table order, each entry's replacement name (else its
  own) count times. Clients look entries up by actor and skip unknown ones.
"""

import json
import pathlib
import struct
import sys
import zipfile

ENT = 0x347869CE492DC7DA
NETT = 0xC29715D62E039402
NONE = 0xFFFFFFFFFFFFFFFF


def heads(s, limit=4096):
    n = min(len(s), limit) // 8
    q = [struct.unpack_from("<Q", s, 8 * i)[0] for i in range(n)]
    out = []
    for i in range(n - 5):
        if q[i + 2] == 1 << 32 and q[i + 1] == 0 and q[i + 3] == 0 and q[i + 4] == q[i + 5] and q[i + 5] and q[i] % q[i + 5] == 0:
            out.append((q[i], q[i + 5], q[i] // q[i + 5]))
    return out


def sections(s):
    """(start, count, stride) per section: packed back to back, ending at the
    resource's end, u64 sections 8-aligned."""
    h = heads(s)
    o, starts = len(s), []
    for size, _, _ in reversed(h):
        o -= size
        o -= o % 8
        starts.append(o)
    return [(a, n, st) for a, (_, n, st) in zip(reversed(starts), h)]


def net_names(ent, tab):
    sec = sections(ent)
    a0, n, _ = sec[2]
    b0 = sec[3][0]
    names = [struct.unpack_from("<Q", ent, a0 + 8 * i)[0] for i in range(n)]
    repl = {names[i]: struct.unpack_from("<Q", ent, b0 + 8 * i)[0] for i in range(n)}
    t0, count, stride = sections(tab)[0]
    out = []
    for k in range(count):
        name, flags = struct.unpack_from("<QQ", tab, t0 + stride * k + 8)
        r = repl.get(name, NONE)
        inst = (flags >> 16) & 0xFFFF
        out += [r if r != NONE else name] * (1 if inst == 0xFFFF else inst)
    return out


def main(argv):
    sys.path.insert(0, argv[1])
    import rad_store

    mdir, level = pathlib.Path(argv[2]), int(argv[3], 16)
    rest = argv[4:]
    kf = rest.pop(0) if rest and not rest[0].startswith("--") else None
    opts = dict(zip(rest[::2], rest[1::2]))

    stock = {}
    for p in sorted(mdir.iterdir()):
        if p.is_file() and "." not in p.name:
            man = rad_store.Manifest(p)
            rd = rad_store.Reader(man)
            for e in man.fc:
                stock.setdefault((e[0], e[1]), (rd, e))

    def get(t):
        rd, e = stock[(t, level)]
        return rd.read(e)

    res = {ENT: None, NETT: None}
    if kf:
        z = zipfile.ZipFile(kf)
        m = json.loads(z.read("manifest.json"))
        out = pathlib.Path(opts.get("--unpack", "kfclvl_unpacked"))
        for mem in m["members"]:
            dst = out / "pkg" / pathlib.Path(mem["path"]).relative_to("overlay/pkg")
            dst.parent.mkdir(parents=True, exist_ok=True)
            dst.write_bytes(z.read(mem["path"]))
        man = rad_store.Manifest(out / "pkg/rad15/win10/manifests" / m["adds"]["package"])
        rd = rad_store.Reader(man)
        rows = {(e[0], e[1]): e for e in man.fc}
        for o in m["overrides"]:
            t = int(o["type"], 16)
            if t in res:
                res[t] = rd.read(rows[(t, int(o["alias"], 16))])
    ent = res[ENT] or get(ENT)
    tab = res[NETT] or get(NETT)
    names = net_names(ent, tab)

    if "--merge" in opts:
        d = bytes.fromhex("".join(open(opts["--merge"]).read().split()))
        n = (len(d) - 8) // 10
        old = [struct.unpack_from("<Q", d, 8 + 8 * i)[0] for i in range(n)]
        hs = [struct.unpack_from("<H", d, 8 + 8 * n + 2 * i)[0] for i in range(n)]
        extra = [v for v in names if v not in old]
        base = int(opts["--base-handle"], 0)
        body = d[:8] + b"".join(struct.pack("<Q", v) for v in old + extra)
        body += b"".join(struct.pack("<H", h) for h in hs + [base + i for i in range(len(extra))])
        pathlib.Path(opts["--out"]).write_text(body.hex() + "\n")
        print(f"{len(old)} kept, {len(extra)} added on {base:#x}..{base + len(extra) - 1:#x}")
    else:
        for v in names:
            print(f"{v:016x}")


if __name__ == "__main__":
    main(sys.argv)
