# tier: 6
# features: typing, types, cpython_suite
# expect: stdout
# types.GenericAlias substitution follows _Py_subs_parameters: TypeVarTuple arguments are
# spliced, ParamSpec/Concatenate and the typing helpers' checks apply (test_typing).
from typing import Callable, Concatenate, Generic, ParamSpec, TypeVar, TypeVarTuple, Unpack
import collections.abc

T, T1, T2 = TypeVar("T"), TypeVar("T1"), TypeVar("T2")
Ts = TypeVarTuple("Ts")
P, P2 = ParamSpec("P"), ParamSpec("P2")

def show(thunk):
    try:
        print(repr(thunk()))
    except TypeError as error:
        print("TypeError:", error)

show(lambda: tuple[T, *Ts][int, str, bool])
show(lambda: tuple[T, *Ts][int])
show(lambda: tuple[*Ts, T][int, *tuple[str, ...]])
show(lambda: tuple[list[T], *Ts][int, *tuple[str, bool]])
show(lambda: tuple[*tuple[T1, T2], ...][int, str])
show(lambda: dict[T1, T2][int])
show(lambda: dict[T1, T2][int, str, bytes])
show(lambda: list[T][Generic])
show(lambda: list[T][3])
show(lambda: list[T][*Ts])
show(lambda: collections.abc.Callable[P, T][[int, str], bool])
show(lambda: collections.abc.Callable[P, T][Concatenate[int, P2], bool])
show(lambda: collections.abc.Callable[Concatenate[int, P], T][[str], bool])
show(lambda: Callable[P, T][Concatenate[int, P2], bool])
show(lambda: Callable[[int, T], T][str])
show(lambda: list[[T]][str])
show(lambda: list[T1][int].__parameters__)
show(lambda: tuple[Unpack[Ts]][int, str])
