# RUN: %tiers %s
# STDOUT: ok
# Large strs and byte strings that die young, one minor collection after the one that first
# reaches them: weak references, interning and finalizers still see each of them die.
import gc
import sys
import weakref


class S(str):
    pass


class D(str):
    def __del__(self):
        deleted.append(len(self))


deleted = []
refs = []
keep = None
for i in range(40):
    s = S("x" * 3_000_000)
    refs.append(weakref.ref(s))
    t = sys.intern("y" * 2_000_000 + str(i))
    d = D("z" * 2_000_000)
    b = bytes(2_000_000)
    if i == 20:
        keep = s
    del s, t, d, b
gc.collect()
gc.collect()
assert sum(r() is None for r in refs) == 39, [r() is None for r in refs]
assert refs[20]() is keep
for i in range(40):
    u = sys.intern("y" * 2_000_000 + str(i))
    assert len(u) == 2_000_000 + len(str(i))
assert len(deleted) == 40 and set(deleted) == {2_000_000}, len(deleted)
print("ok")
