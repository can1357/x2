# tier: 6
# features: py315, typing, union
# expect: stdout
# `|` of types, generic aliases, sentinels and TypeAliasType: only unionable operands.
import collections.abc
import typing

type X = int
type Y = list[int]
T = typing.TypeVar('T')
P = typing.ParamSpec('P')
Ts = typing.TypeVarTuple('Ts')
S = sentinel('S')

cases = [
    ('Union | alias', lambda: typing.Union[int, str] | X),
    ('alias | Union', lambda: X | typing.Union[int, str]),
    ('alias | None', lambda: X | None),
    ('None | alias', lambda: None | X),
    ('alias | str', lambda: X | 'Fwd'),
    ('str | alias', lambda: 'Fwd' | X),
    ('GenericAlias | alias', lambda: list[int] | X),
    ('alias | GenericAlias', lambda: X | list[int]),
    ('alias | alias', lambda: X | Y),
    ('alias | itself', lambda: X | X),
    ('int | alias', lambda: int | X),
    ('Optional | alias', lambda: typing.Optional[int] | X),
    ('typing.List | alias', lambda: typing.List[int] | X),
    ('alias | Literal', lambda: X | typing.Literal[1]),
    ('TypeVar | alias', lambda: T | X),
    ('alias | TypeVar', lambda: X | T),
    ('Any | alias', lambda: typing.Any | X),
    ('Annotated | alias', lambda: typing.Annotated[int, 1] | X),
    ('abc.Callable | alias', lambda: collections.abc.Callable[[int], int] | X),
    ('sentinel | alias', lambda: S | X),
    ('alias | 1', lambda: X | 1),
    ('TypeVarTuple | int', lambda: Ts | int),
    ('int | TypeVarTuple', lambda: int | Ts),
    ('ParamSpecArgs | int', lambda: P.args | int),
    ('GenericAlias | 1', lambda: list[int] | 1),
    ('int | 1', lambda: int | 1),
    ('sentinel | 1', lambda: S | 1),
]
for label, make in cases:
    try:
        result = make()
    except TypeError as error:
        print(label, '!!', error)
    else:
        print(label, '->', repr(result), type(result).__name__)
