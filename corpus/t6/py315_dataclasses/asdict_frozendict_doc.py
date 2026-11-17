# tier: 6
# features: py315, dataclasses, frozendict
# expect: stdout
# asdict/astuple recurse into frozendicts; the auto __doc__ is computed lazily.
from dataclasses import dataclass, asdict, astuple, field
@dataclass
class Point:
    x: int
    y: int = 0
@dataclass
class Shape:
    name: str
    points: frozendict = field(default_factory=frozendict)
s = Shape("tri", frozendict(a=Point(1, 2), b=Point(3)))
d = asdict(s)
print(d, type(d["points"]).__name__, type(d["points"]["a"]).__name__)
t = astuple(s)
print(t, type(t[1]).__name__)
print(asdict(s, dict_factory=frozendict))
print("__doc__" in Point.__dict__, Point.__doc__)
print(Shape.__doc__)
@dataclass
class Documented:
    """Has its own docstring."""
    v: int
print(Documented.__doc__)
@dataclass
class Fwd:
    ref: "Undefined"
    n: int = 1
print(Fwd.__doc__)
class Base:
    pass
@dataclass
class Child(Base):
    z: list = field(default_factory=list)
print(Child.__doc__, Child.__dict__["__doc__"] if "__doc__" in Child.__dict__ else None)
