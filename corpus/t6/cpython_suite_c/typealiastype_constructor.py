# tier: 6
# features: typing, cpython_suite
# expect: stdout
# TypeAliasType(name, value, *, type_params=(), qualname=None): keyword-only arguments,
# default ordering, read-only __name__/__qualname__, writable __module__, and
# __parameters__ unpacking TypeVarTuples (test_type_aliases).
from typing import ParamSpec, TypeAliasType, TypeVar, TypeVarTuple, Unpack

def show(thunk):
    try:
        print(repr(thunk()))
    except (TypeError, AttributeError) as error:
        print(type(error).__name__ + ":", error)

T, D = TypeVar("T"), TypeVar("D", default=int)
P, Ts = ParamSpec("P"), TypeVarTuple("Ts", default=Unpack[tuple[int]])
TA = TypeAliasType("TA", str, qualname="Class.TA")
show(lambda: (TA.__name__, TA.__qualname__, TA.__module__, TA))
show(lambda: TypeAliasType(name="TB", value=int, type_params=(), qualname=None).__qualname__)
show(lambda: TypeAliasType("TA", list, ()))
show(lambda: TypeAliasType("TA"))
show(lambda: TypeAliasType("TA", list, type_params=42))
show(lambda: TypeAliasType("TA", list, qualname=range(5)))
show(lambda: TypeAliasType("A", int, type_params=(T, D)).__type_params__)
show(lambda: TypeAliasType("A", int, type_params=(D, T)))
show(lambda: TypeAliasType("A", int, type_params=(Ts, P)))
show(lambda: TypeAliasType("A", int, type_params=(T, 2)))
show(lambda: setattr(TA, "__name__", "X"))
show(lambda: setattr(TA, "__qualname__", "X"))
TA.__module__ = "ham.spam"
show(lambda: TA.__module__)
type Alias[A, *As, **Ps] = tuple[A, *As]
show(lambda: (Alias.__type_params__, Alias.__parameters__, Alias.__module__))
del Alias.__module__
show(lambda: Alias.__module__)
