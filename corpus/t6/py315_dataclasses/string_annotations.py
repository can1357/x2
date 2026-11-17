# tier: 6
# features: py315, dataclasses, annotations
# expect: stdout
# String annotations naming ClassVar/InitVar/KW_ONLY through dotted modules.
import dataclasses
import typing
import dataclasses as dc
from dataclasses import dataclass, fields
@dataclass
class A:
    a: "typing.ClassVar[int]" = 1
    b: "dataclasses.InitVar[int]" = 2
    c: "dc.KW_ONLY"
    d: int = 3
    e: "typing . ClassVar" = 5
    def __post_init__(self, b):
        self.got_b = b
print([f.name for f in fields(A)], [f.kw_only for f in fields(A)])
obj = A(b=10, d=4)
print(obj, obj.got_b, A.a, A.e)
try:
    A(10, 4)
except TypeError as exc:
    print("TypeError", exc)
@dataclass
class B:
    x: "typing.List[int]" = dataclasses.field(default_factory=list)
    y: "nonexistent.ClassVar[int]" = 0
print([f.name for f in fields(B)], B())
@dataclass(slots=True)
class S:
    v: int
print(S(1), "__dict__" in S.__dict__, S.__slots__, hasattr(S(1), "__dict__"))
@dataclass(slots=True, weakref_slot=True)
class W:
    v: int
print(W.__slots__)
