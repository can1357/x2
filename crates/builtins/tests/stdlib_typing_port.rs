//! The `typing` port against its source.
//!
//! One program records the module's surface (every name in namespace order with its kind,
//! the classes with their MROs, attributes and protocol members, `__all__`, the docstring),
//! its tables (`EXCLUDED_ATTRIBUTES`, `_PROTO_ALLOWLIST`, `_prohibited`, `_special`, the
//! `_cleanups` order, `_caches`), the type variables, `NoExtraItems`, `_NamedTuple`,
//! `_TypedDict` and the `__mro_entries__` hooks, the deprecated aliases with their docs, and
//! behavior: subscription, `Generic`, runtime protocols, `NamedTuple` and `TypedDict` in both
//! forms, `get_type_hints`, `assert_never`, overloads, `ParamSpec` (pickled through the
//! `copyreg` registrations), `TypeVarTuple`, the decorators, `NewType`, the special forms,
//! pickling aliases, `evaluate_forward_ref`, `get_protocol_members`. It runs once with the
//! ports and once with `-X native_stdlib=off`; the records must be equal.
//!
//! Budget: two Match interpreters, normal GC.

mod support;
#[path = "support/port_report.rs"]
mod port_report;

const REPORT: &str = r#"
import builtins, pickle, re, sys, typing
from typing import *

out = []
def note(*parts):
    out.append(re.sub(r' at 0x[0-9a-f]+', '', ' | '.join(str(p) for p in parts)))

def attempt(label, function):
    try:
        note(label, 'ok', repr(function()))
    except BaseException as error:
        note(label, 'raised', type(error).__name__, str(error))

def describe(value):
    kind = type(value).__name__
    if isinstance(value, (int, str, type(None))):
        return kind + ' ' + repr(value)[:60]
    if isinstance(value, (tuple, list, dict, set, frozenset)):
        return '%s len %d' % (kind, len(value))
    if kind == 'function':
        return 'function %s %s' % (value.__qualname__, value.__code__.co_firstlineno)
    if isinstance(value, type) or kind == 'module':
        return kind + ' ' + getattr(value, '__name__', '?')
    return kind + ' ' + repr(value)[:80]

note('doc', repr(typing.__doc__)[:200])
note('all', typing.__all__)
for name, value in list(vars(typing).items()):
    if name.startswith('__') and name.endswith('__') and name != '__all__':
        continue
    note('name', name, describe(value))
    if isinstance(value, type) and value.__module__ == 'typing':
        note('class', name, type(value).__name__, [base.__qualname__ for base in value.__mro__], sorted(vars(value)),
             getattr(value, '__protocol_attrs__', None) and sorted(value.__protocol_attrs__), getattr(value, '__firstlineno__', None))
note('tables', sorted(typing.EXCLUDED_ATTRIBUTES), typing._PROTO_ALLOWLIST, sorted(typing._prohibited), sorted(typing._special),
     list(typing._TYPING_INTERNALS) == list(frozenset(sorted(typing._TYPING_INTERNALS))) or 'order', typing._ASSERT_NEVER_REPR_MAX_LENGTH)
note('cleanups', len(typing._cleanups), [getattr(getattr(f, '__self__', None), '__wrapped__', None).__qualname__ for f in typing._cleanups],
     len(typing._caches))
note('variables', [(v.__name__, v.__module__, v.__covariant__, v.__contravariant__, v.__bound__, v.__constraints__)
                   for v in (typing.T, typing.KT, typing.VT, typing.T_co, typing.V_co, typing.VT_co, typing.T_contra, typing.CT_co, AnyStr)])
note('sentinels', repr(typing.NoExtraItems), typing.NoExtraItems.__module__, typing._NamedTuple.__module__, type(typing._NamedTuple).__name__,
     typing._TypedDict.__module__, type(typing._TypedDict).__name__, typing.NamedTuple.__mro_entries__.__name__,
     typing.TypedDict.__mro_entries__.__qualname__, typing.TypedDict.__mro_entries__((dict,)) == (typing._TypedDict,))
for alias in (Hashable, Callable, Tuple, List, Dict, DefaultDict, Generator, AsyncGenerator, Type, AbstractSet, OrderedDict, Counter, ChainMap, Deque):
    note('alias', repr(alias), alias.__origin__, alias._nparams, alias._inst, getattr(alias, '_defaults', None), (alias.__doc__ or '')[:50])
note('subscripts', List[int], Dict[str, List[int]], Callable[[int], str], Tuple[int, ...], Generator[int], Optional[int], Union[int, str],
     Type[int], Literal[1, 'a'], Annotated[int, 'm'], get_origin(List[int]), get_args(Dict[str, int]))
class Box(Generic[typing.T]):
    pass
note('generic', Box[int], Box.__parameters__, Box[int].__origin__ is Box, Box.__orig_bases__)
@runtime_checkable
class Closer(Protocol):
    def close(self) -> None: ...
class HasClose:
    def close(self): pass
note('protocol', isinstance(HasClose(), Closer), isinstance(1, Closer), Closer.__protocol_attrs__, isinstance(1, SupportsInt),
     issubclass(list, Iterable), isinstance([], Sized))
attempt('protocol check', lambda: isinstance(1, Protocol))
class Point(NamedTuple):
    x: int
    y: int = 2
note('namedtuple', Point(1), Point._fields, Point._field_defaults, Point.__orig_bases__, NamedTuple('P', [('a', int)])(3))
attempt('namedtuple prohibited', lambda: NamedTuple('Q', [('_fields', int)]))
class Movie(TypedDict, total=False):
    title: str
    year: int
note('typeddict', Movie(title='x'), Movie.__total__, sorted(Movie.__optional_keys__), [base.__name__ for base in Movie.__orig_bases__], TypedDict('TD', {'a': int}).__annotations__)
def annotated(a: 'int', b: List['str'] = None) -> Optional[int]: ...
note('hints', get_type_hints(annotated), get_type_hints(Point), cast(int, 'x'), assert_type(1, int))
attempt('assert_never', lambda: assert_never('x' * 200))
@overload
def over(a: int) -> int: ...
@overload
def over(a: str) -> str: ...
def over(a): return a
note('overload', len(get_overloads(over)), over(3))
P = ParamSpec('P')
note('paramspec', P.args, P.kwargs, Concatenate[int, P], Callable[P, int], pickle.loads(pickle.dumps(P.args)) == P.args, P.__module__)
Ts = TypeVarTuple('Ts')
note('typevartuple', Unpack[Ts], tuple[*Ts], Ts.__module__)
@final
class Leaf: pass
@override
def method(self): pass
note('decorators', Leaf.__final__, method.__override__, dataclass_transform()(Leaf) is Leaf, no_type_check(annotated) is annotated)
note('misc', TYPE_CHECKING, Text is str, typing.IO.__parameters__, typing.TextIO.__mro__[1].__name__, NewType('UserId', int)(5),
     repr(NewType('UserId', int)), reveal_type.__name__, repr(Any), repr(Never), LiteralString, Self, ClassVar[int], Final[int], Required[int],
     ReadOnly[int], TypeGuard[int], TypeIs[int], typing.NoDefault, typing._Func.__value__)
for alias in (List, Callable, Tuple, Dict[str, int], Optional[int]):
    note('pickle', pickle.loads(pickle.dumps(alias)) == alias)
note('evaluate', typing.evaluate_forward_ref(ForwardRef('int')), typing.get_protocol_members(Closer))

builtins.PORT_REPORT = out
"#;

#[test]
fn the_port_reports_what_the_source_reports() {
    port_report::assert_ports_match_sources(REPORT);
}
