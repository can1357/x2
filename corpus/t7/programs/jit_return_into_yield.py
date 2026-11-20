# tier: 7
# features: program, jit, generators, calls
# expect: stdout
# A shared return stitch can jump into one generator's continuation but must
# return to the interpreter at the other generator's unpatchable YIELD.

import sys


active = None
captured = None


def descend(n):
    if n == 0:
        return 1
    return descend(n - 1) + n


def recur(n):
    global captured
    if active is not None:
        assert active.gi_running
        try:
            active.send(None)
        except ValueError as error:
            assert str(error) == "generator already executing"
        else:
            raise AssertionError("recursive send succeeded")
        captured = sys._getframe()
    return descend(n)


def direct(n):
    return (recur(i) for i in range(n))


def with_add(n):
    return (recur(i) + 1 for i in range(n))


checksum = 0
for _ in range(300):
    checksum += sum(with_add(8)) + sum(direct(8))
print(checksum)

active = direct(5)
print(next(active))
first = captured
print(next(active))
assert first.f_locals["n"] == 0
assert captured.f_locals["n"] == 1
try:
    active.throw(RuntimeError("thrown into a suspended generator"))
except RuntimeError as error:
    print(error)
print(active.gi_frame is None)

active = direct(5)
assert next(active) == 1
active.close()
print(active.gi_frame is None)
