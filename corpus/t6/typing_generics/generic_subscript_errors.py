# tier: 6
# features: typing, generics, messages
# expect: stdout
# Error messages of subscripting Generic, Protocol and generic classes.
from typing import Generic, Protocol, TypeVar

T = TypeVar("T")
U = TypeVar("U")
D = TypeVar("D", default=int)


class Box(Generic[T, U]):
    pass


class WithDefault(Generic[T, D]):
    pass


class Proto(Protocol[T]):
    pass


class Plain:
    pass


class Concrete(Box[int, str]):
    pass


cases = [
    lambda: Protocol[int],
    lambda: Protocol[T, T],
    lambda: Protocol[()],
    lambda: Generic[int],
    lambda: Generic[()],
    lambda: Generic[T, T],
    lambda: Box[int],
    lambda: Box[int, str, bytes],
    lambda: WithDefault[()],
    lambda: WithDefault[int, str, bytes],
    lambda: Proto[int, str],
    lambda: Concrete[int],
]
for case in cases:
    try:
        print("ok", case())
    except TypeError as error:
        print("TypeError:", error)
print(WithDefault[str], WithDefault[str, bytes])
