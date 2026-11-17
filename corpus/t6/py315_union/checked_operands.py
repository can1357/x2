# tier: 6
# features: py315, typing, union
# expect: stdout
# `|` of unions, TypeVar and ParamSpec, and Union[...]: operands pass typing._type_check.
import collections.abc
import typing

type X = int
type Y = list[int]
T = typing.TypeVar('T')
P = typing.ParamSpec('P')
Ts = typing.TypeVarTuple('Ts')
S = sentinel('S')

cases = [
    ('Union | str', lambda: (int | str) | 'Fwd'),
    ('str | Union', lambda: 'Fwd' | (int | str)),
    ('Union | 1', lambda: (int | str) | 1),
    ('Union | list', lambda: (int | str) | []),
    ('Union | Final', lambda: (int | str) | typing.Final),
    ('Union | ClassVar', lambda: (int | str) | typing.ClassVar[int]),
    ('TypeVar | 1', lambda: T | 1),
    ('str | TypeVar', lambda: 'F' | T),
    ('ParamSpec | int', lambda: P | int),
    ('Unpack | int', lambda: typing.Unpack[Ts] | int),
    ('Union[alias, alias]', lambda: typing.Union[X, Y]),
    ('Union[int, str]', lambda: typing.Union[int, 'Fwd']),
    ('substitution', lambda: (int | T)['F']),
    ('substitution 1', lambda: (int | T)[1]),
]
for label, make in cases:
    try:
        result = make()
    except TypeError as error:
        print(label, '!!', error)
    else:
        print(label, '->', repr(result), type(result).__name__)
