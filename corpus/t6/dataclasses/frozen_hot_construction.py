# tier: 6
# features: dataclasses
# expect: stdout
# Frozen dataclasses built in hot loops: their generated `__init__` calls
# `object.__setattr__`, which a trace stores directly, bypassing the class's own
# `__setattr__`, which still refuses assignment afterwards.
from dataclasses import FrozenInstanceError, dataclass


@dataclass(frozen=True)
class Point:
    x: float
    y: float
    z: float
    w: float
    tag: str
    n: int


@dataclass(frozen=True, slots=True)
class Slim:
    a: int
    b: int


def points():
    total = 0.0
    for i in range(3000):
        p = Point(i * 0.5, 1.0, 2.0, 3.0, "t", i)
        total += p.x + p.n
    return total, p


def slims():
    product = 0
    for i in range(3000):
        s = Slim(i, 2)
        product += s.a * s.b
    return product, s


total, p = points()
print(total, p)
try:
    p.x = 1.0
except FrozenInstanceError as e:
    print(type(e).__name__, e)
print(*slims())
