"""Classes and types: dataclasses, enum, ABCs, typing, numbers, SimpleNamespace, weakref, inspect.

Library kernels of docs/roadmap/stdlib-in-rust.md (P0, "Library rows in the micro table"):
one loop per library operation, each run once at the size in KERNELS (about 8 ms under
CPython 3.13, at most about 20 ms under x2 when the plan measured it). Each returns a value
of the operation it times; the row prints a checksum of those values.
"""

import collections.abc
import dataclasses
import enum
import inspect
import numbers
import types
import typing
import weakref

def _add3(a, b, c): return a + b + c
@dataclasses.dataclass
class _DC:
    x: int
    y: float = 0.0
    z: str = ''
class _E(enum.Enum):
    A = 1; B = 2
class _F(enum.IntFlag):
    R = 1; W = 2
class _W: pass


def dataclass_new_eq(n):
    a = _DC(1, 2.0, 'a')
    for i in range(n // 2): _DC(i, 2.0, 'a') == a
    return _DC(1, 2.0, 'a') == a, repr(a)


def dataclass_asdict_replace(n):
    a = _DC(1, 2.0, 'a')
    for i in range(n // 20): dataclasses.asdict(a); dataclasses.replace(a, x=2)
    return dataclasses.asdict(a), dataclasses.replace(a, x=2)


def enum_lookup_value(n):
    for i in range(n // 2): _E(1); _E.A.value; _E['B']
    return _E(1), _E.A.value, _E['B']


def enum_flag_ops(n):
    for i in range(n // 4): (_F.R | _F.W) & _F.R
    return (_F.R | _F.W) & _F.R


def abc_isinstance(n):
    M = collections.abc.Mapping; S = collections.abc.Sequence; I = collections.abc.Iterable
    d = {}; l = []
    for i in range(n // 2): isinstance(d, M); isinstance(l, S); isinstance(l, I)
    return isinstance(d, M), isinstance(l, S), isinstance(l, I)


def typing_cast_namedtuple_generic(n):
    c = typing.cast
    for i in range(n // 2): c(int, i); typing.List[int]; typing.Optional[str]
    return c(int, 1), typing.List[int], typing.Optional[str]


def isinstance_numbers(n):
    N = numbers.Number; R = numbers.Real
    for i in range(n // 2): isinstance(i, N); isinstance(1.5, R)
    return isinstance(1, N), isinstance(1.5, R)


def types_simplenamespace(n):
    for i in range(n // 2): types.SimpleNamespace(a=1, b=2).a
    return types.SimpleNamespace(a=1, b=2)


def weakref_ref_deref(n):
    o = _W()
    for i in range(n // 2): weakref.ref(o)()
    return weakref.ref(o)() is o


def weak_value_dict(n):
    d = weakref.WeakValueDictionary(); o = _W()
    for i in range(n // 10): d[i & 15] = o; d.get(i & 15)
    return len(d), d.get(3) is o


def inspect_signature(n):
    for i in range(n // 1000): inspect.signature(_add3)
    return str(inspect.signature(_add3))


KERNELS = (
    (dataclass_new_eq, 130_000),
    (dataclass_asdict_replace, 140_000),
    (enum_lookup_value, 65_000),
    (enum_flag_ops, 42_000),
    (abc_isinstance, 73_000),
    (typing_cast_namedtuple_generic, 84_000),
    (isinstance_numbers, 72_000),
    (types_simplenamespace, 160_000),
    (weakref_ref_deref, 380_000),
    (weak_value_dict, 270_000),
    (inspect_signature, 2_200_000),
)


def main():
    results = [kernel(n) for kernel, n in KERNELS]
    checksum = 0
    for char in repr(results):
        checksum = (checksum * 31 + ord(char)) % 1_000_000_007
    print(len(results), checksum)


main()
