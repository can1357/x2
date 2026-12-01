# RUN: %tiers %s
# STDOUT: ok
# Dicts filled without deletions grow by resizing their buffer in place (or into a buffer
# reserving room for later growth): order, lookups, string and general entries, and later
# deletions, updates and collections all see the entries the fill stored.
import gc


def check(d, keys, value):
    assert len(d) == len(keys), (len(d), len(keys))
    assert list(d) == keys
    for k in keys[:: max(1, len(keys) // 997)]:
        assert d[k] == value(k), k
    assert next(reversed(d)) == keys[-1]


# General (int) keys, through every growth from empty to a large buffer.
ints = {}
for i in range(300_000):
    ints[i * 7] = i
    if i in (5, 100, 5_000, 60_000):
        gc.collect()
check(ints, [i * 7 for i in range(300_000)], lambda k: k // 7)

# String-only keys, then a first non-string key widens the entries.
strs = {}
for i in range(100_000):
    strs["k%d" % i] = i
check(strs, ["k%d" % i for i in range(100_000)], lambda k: int(k[1:]))
strs[1.5] = -1
assert strs[1.5] == -1 and strs["k99999"] == 99999 and len(strs) == 100_001

# Heap values stay reachable across growth and collections.
objs = {}
for i in range(50_000):
    objs[i] = [i]
gc.collect()
assert all(objs[i] == [i] for i in range(0, 50_000, 13))

# Deleting after growth, then growing again, keeps order.
for i in range(0, 300_000, 2):
    del ints[i * 7]
for i in range(300_000, 400_000):
    ints[i * 7] = i
check(ints, [i * 7 for i in range(1, 300_000, 2)] + [i * 7 for i in range(300_000, 400_000)],
      lambda k: k // 7)

# Instance dicts and comprehension-built dicts grow the same way.
class C:
    pass


c = C()
for i in range(20_000):
    setattr(c, "a%d" % i, i)
assert c.a19999 == 19999 and len(vars(c)) == 20_000
comp = {i: str(i) for i in range(100_000)}
check(comp, list(range(100_000)), str)
print("ok")
