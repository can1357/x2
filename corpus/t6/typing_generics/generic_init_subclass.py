# tier: 6
# features: typing, generics, init_subclass
# expect: stdout
# Class creation over Generic and Protocol bases: parameter collection and its errors.
from typing import Generic, Protocol, TypeVar

T = TypeVar("T")
U = TypeVar("U")
V = TypeVar("V")


class A(Generic[T]):
    pass


class B(Protocol[U]):
    pass


class Both(A[T], B[U]):
    pass


class Ordered(A[U], Generic[U, T]):
    pass


print(Both.__parameters__, Ordered.__parameters__)


def define(bases):
    try:
        exec("class Made(*bases): pass", {"bases": bases}, ns := {})
        print("ok", ns["Made"].__parameters__)
    except TypeError as error:
        print("TypeError:", error)


define((A[T], Generic[U]))
define((A[T], B[V], Generic[U]))
define((Generic[T], Generic[U]))
define((Generic,))
define((Protocol,))
define((A[int], Protocol))
define((B[T], Protocol[T]))
