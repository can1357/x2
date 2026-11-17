# tier: 6
# features: builtins, typing, pickle
# expect: stdout
# __reduce__ and __mro_entries__ of TypeVar, ParamSpec, TypeVarTuple, TypeAliasType and ParamSpec parts.
import pickle
from typing import ParamSpec, TypeVar, TypeVarTuple

T = TypeVar("T")
P = ParamSpec("P")
Ts = TypeVarTuple("Ts")
type Alias = int
for obj in (T, P, Ts, Alias):
    print(type(obj).__name__, obj.__reduce__(), pickle.loads(pickle.dumps(obj)) is obj)
for obj in (T, P, Ts, P.args, P.kwargs):
    try:
        obj.__mro_entries__(())
    except TypeError as exc:
        print(type(obj).__name__, exc)
    try:
        class C(obj):
            pass
    except TypeError as exc:
        print("class", exc)
print(TypeVar.__mro_entries__.__text_signature__, TypeVar.__reduce__.__text_signature__)
