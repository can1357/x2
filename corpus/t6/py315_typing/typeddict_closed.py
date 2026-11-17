# tier: 6
# features: py315, typing
# expect: stdout
# TypedDict closed= and extra_items= (PEP 728) and stricter NamedTuple/TypedDict calls.
from typing import TypedDict, NamedTuple, NoExtraItems, ReadOnly
class Closed(TypedDict, closed=True):
    a: int
class Extra(TypedDict, extra_items=ReadOnly[str]):
    a: int
class Plain(TypedDict):
    a: int
class Child(Closed):
    b: str
for td in (Closed, Extra, Plain, Child):
    print(td.__name__, td.__closed__, td.__extra_items__, sorted(td.__required_keys__))
Fn = TypedDict("Fn", {"x": int}, closed=False)
print(Fn.__closed__, Fn.__extra_items__ is NoExtraItems, Fn(x=1))
for thunk in (lambda: TypedDict("X", {"a": int}, closed=True, extra_items=int),
              lambda: TypedDict("X"),
              lambda: TypedDict("X", None),
              lambda: NamedTuple("P"),
              lambda: NamedTuple("P", x=int),
              lambda: NamedTuple("P", None)):
    try:
        result = thunk()
        print("ok", result.__name__, getattr(result, "_fields", None))
    except TypeError as exc:
        print("TypeError", exc)
P = NamedTuple("P", [("x", int), ("y", float)])
print(P(1, 2.0), P.__annotations__)
