# tier: 6
# features: py315, enum
# expect: stdout
# Flag members with negative values are inverted against the defined bits (3.15).
from enum import Flag, IntFlag, auto, STRICT, CONFORM, KEEP, EJECT
class Perm(Flag):
    R = 4
    W = 2
    X = 1
    NOT_R = -5
    NONE = 0
print(repr(Perm.NOT_R), Perm.NOT_R.value, Perm.NOT_R == Perm.W | Perm.X)
print(list(Perm), [m.name for m in Perm.__members__.values()])
class Color(IntFlag):
    RED = 1
    GREEN = 2
    BLUE = 4
    NOT_RED = -2
print(repr(Color.NOT_RED), int(Color.NOT_RED), Color.NOT_RED == Color.GREEN | Color.BLUE)
print(sorted(n for n in dir(Perm) if not n.startswith("_")))
print(sorted(n for n in dir(Color) if n.isupper()))
for boundary in (STRICT, CONFORM, KEEP, EJECT):
    class B(Flag, boundary=boundary):
        A = 1
        C = 4
    try:
        print(boundary.name, repr(B(-1)), repr(B(-2)))
    except ValueError as exc:
        print(boundary.name, "ValueError", exc)
print(repr(~Perm.R), repr(~Perm.NONE), repr(Perm(7)))
