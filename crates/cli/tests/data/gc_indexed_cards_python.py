# RUN: %tiers --jit-hotloop=3 --gc-verify %s
# RUN: %tiers --jit-hotloop=3 --gc-stress %s
# STDOUT: survived

import gc

items = [None] * 4096
mapping = dict.fromkeys(str(i) for i in range(2048))
gc.collect(0)


def overwrite(items, mapping, base):
    for i in range(24):
        items[128 + (i & 7)] = [base + i]
        mapping["129"] = [base - i]
        mapping["1701"] = [base + i]


for generation in (0, 2, 0):
    base = generation + 100
    overwrite(items, mapping, base)
    gc.collect(generation)
    for i in range(8):
        assert items[128 + i][0] == base + 16 + i
    assert mapping["129"][0] == base - 23
    assert mapping["1701"][0] == base + 23

class Carded(list):
    # Give these lists an uncommon allocation size so reuse does not require filling
    # the runtime's ordinary list arenas.
    __slots__ = tuple(f"pad_{i}" for i in range(443))


anchor = Carded()  # Keep the arena when the other owner dies.


def abandoned_owner():
    owner = Carded()
    owner.extend([None] * 4096)
    gc.collect(0)
    owner[128] = [7]
    return id(owner)


reclaimed = abandoned_owner()
gc.collect(2)
# Empty Carded instances have the same layout as the abandoned out-of-line owner.
# Keep nonmatching candidates so the allocator advances instead of recycling one slot.
candidates = []
for _ in range(256):
    replacement = Carded()
    if id(replacement) == reclaimed:
        break
    candidates.append(replacement)
else:
    raise AssertionError("collector did not recycle the abandoned owner slot")
replacement.extend([None] * 4096)
gc.collect(0)
replacement[128] = [99]
gc.collect(0)
assert replacement[128][0] == 99

print("survived")
