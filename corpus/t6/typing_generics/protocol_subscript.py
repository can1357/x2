# tier: 6
# features: typing, generics
# expect: stdout
# Protocol[...] and Generic[...] with every kind of type parameter, and their subclasses.
from typing import Generic, ParamSpec, Protocol, TypeVar, TypeVarTuple, Unpack, Callable

T = TypeVar("T")
U = TypeVar("U")
P = ParamSpec("P")
Ts = TypeVarTuple("Ts")


class Proto(Protocol[T]):
    def get(self) -> T: ...


class Pair(Protocol[T, U]):
    pass


class WithSpec(Protocol[P]):
    pass


class WithTuple(Protocol[Unpack[Ts]]):
    pass


class Plain(Generic[T]):
    pass


class Sub(Proto[int], Protocol):
    pass


class Impl(Proto[T]):
    pass


class New[V](Protocol):
    pass


for cls in [Proto, Pair, WithSpec, WithTuple, Plain, Sub, Impl, New]:
    print(cls.__name__, cls.__parameters__, getattr(cls, "_is_protocol", None))
print(Proto.__orig_bases__, Sub.__orig_bases__, Impl.__orig_bases__)
print(Proto[int], Pair[int, str], Pair[None, "Fwd"])
print(WithSpec[[int, str]], WithSpec[...], WithTuple[int, str, bytes])
print(Plain[None], Impl[float], New[int])
print(Proto[int].__origin__ is Proto, Proto[int].__args__)
print(Protocol[T], Generic[T, U], Protocol[P])
print(isinstance(Sub, type), Proto[int] == Proto[int])
