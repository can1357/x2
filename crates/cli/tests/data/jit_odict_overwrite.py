# RUN: %tiers %s
# RUN: --jit=on --baseline=on %s
# RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
# STDOUT: odict overwrite ok

# Overwriting a present key of an OrderedDict (or a subclass that keeps its __setitem__)
# stores into the entry in the trace; insertions, a subclass's own __setitem__, deletion
# during the loop and iteration while overwriting keep CPython's results.
from collections import OrderedDict


def check(ok, what):
    if not ok:
        raise AssertionError(what)


class Keeps(OrderedDict):
    pass


class Doubles(OrderedDict):
    def __setitem__(self, key, value):
        super().__setitem__(key, value * 2)


def overwrite(d, rounds):
    for i in range(rounds):
        d[i % 7] = i
        if i % 50 == 49:
            d["x%d" % i] = i      # an insertion moves nothing earlier
        if i % 97 == 96:
            del d[i % 7]          # the next store of this key appends it
    return list(d.items())


def expected(rounds, scale=1):
    d = {}
    for i in range(rounds):
        d[i % 7] = i * scale
        if i % 50 == 49:
            d["x%d" % i] = i * scale
        if i % 97 == 96:
            del d[i % 7]
    return list(d.items())


for cls, scale in ((OrderedDict, 1), (Keeps, 1), (Doubles, 2)):
    d = cls()
    for k in range(7):
        d[k] = -1
    check(overwrite(d, 3000) == expected(3000, scale), cls.__name__)

# Overwrites while iterating are fine; an insertion while iterating raises.
d = OrderedDict((k, 0) for k in range(20))
for rounds in range(200):
    for k in d:
        d[k] = d[k] + 1
check(list(d.values()) == [200] * 20, "overwrite during iteration")
raised = False
try:
    for k in d:
        d[k] = 0
        if k == 10:
            d["new"] = 1
except RuntimeError as error:
    raised = "mutated during iteration" in str(error)
check(raised, "insertion during iteration")

# Keys of other types still work (the inline store takes ints and strs).
d = OrderedDict([((1, 2), 0), (3.5, 0), ("s", 0), (7, 0)])
for i in range(500):
    d[(1, 2)] = i
    d[3.5] = i
    d["s"] = i
    d[7] = i
check(list(d.items()) == [((1, 2), 499), (3.5, 499), ("s", 499), (7, 499)], "mixed keys")
print("odict overwrite ok")
