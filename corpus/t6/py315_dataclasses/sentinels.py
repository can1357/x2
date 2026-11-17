# tier: 6
# features: py315, dataclasses, sentinel
# expect: stdout
# dataclasses.MISSING and KW_ONLY are sentinels in 3.15.
import dataclasses
from dataclasses import dataclass, field, KW_ONLY, MISSING
print(repr(MISSING), repr(KW_ONLY), type(MISSING).__name__, type(KW_ONLY).__name__)
print(MISSING.__module__, KW_ONLY.__module__, bool(MISSING))
@dataclass
class Item:
    name: str
    _: KW_ONLY
    price: float = 0.0
    tags: list = field(default_factory=list)
f = {x.name: x for x in dataclasses.fields(Item)}
print(f["name"].default is MISSING, f["name"].default_factory is MISSING)
print(f["price"].kw_only, f["tags"].default is MISSING, f["tags"].default_factory is list)
print(f["name"].metadata, type(f["name"].metadata).__name__)
print(field(metadata={"unit": "m"}).metadata, type(field(metadata={"u": 1}).metadata).__name__)
print(Item("x", price=2.5))
try:
    Item("x", 2.5)
except TypeError as exc:
    print("TypeError", exc)
print(repr(field()).count("MISSING") > 0)
import copy, pickle
print(copy.deepcopy(MISSING) is MISSING, pickle.loads(pickle.dumps(MISSING)) is MISSING)
