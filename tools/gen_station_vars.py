"""The lobby gear stations' replicated vars, for src/engine/props.rs.

Native's server (captures/netrec-20261208_043130_7844, two clients swapping
every gun at the lobby's gear stations) answers a station's client events on
net handle 0x4e + i, where i is the station's SetBits index (set * 15 + slot),
by setting that handle's two vars to 0 when its gun is taken, and back to 1.0
when the bit is cleared again. The vars are CSymbol64s of names holding the
handle, like the combat barriers' (`gen_combat_vars.barrier_var`): the
recording's eight handles (0x4e, 0x4f, 0x5d, 0x5e, 0x6c, 0x6d, 0x7b, 0x7c)
all follow from 0x4e's, and all 240 are in the lobby baseline at 1.0.

Prints the Rust table.
"""
from gen_combat_vars import barrier_var

FIRST = 0x4E
A, B = 0x051FA8AF8021D0F4, 0x657594EA8CEA395E  # handle 0x4e's
N = 8 * 15

print(f"pub const STATION_VARS: [(u64, u64); {N}] = [")
for i in range(N):
    h = FIRST + i
    a = A if h == FIRST else barrier_var(FIRST, A, h)
    b = B if h == FIRST else barrier_var(FIRST, B, h)
    print(f"    (0x{a:016x}, 0x{b:016x}), // 0x{h:02x}")
print("];")
