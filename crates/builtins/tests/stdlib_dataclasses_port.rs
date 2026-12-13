//! The `dataclasses` port against its source.
//!
//! One program records the module's surface (every name in namespace order with its kind,
//! the classes, `__all__`), its values (`MISSING`, `KW_ONLY` and their `__module__`,
//! `_HAS_DEFAULT_FACTORY`, the `_FIELD*` markers, `_EMPTY_METADATA`, `_ATOMIC_TYPES`,
//! `_hash_action`, `_auto_docstring`) and behavior: plain, frozen/slots/ordered, keyword-only
//! and `InitVar` dataclasses with their generated methods, docs, `fields`, pickling, `replace`,
//! `deepcopy`, `asdict`/`astuple`, `make_dataclass`, and the errors for mutable defaults,
//! field order and `replace` of an `init=False` field. It runs once with the ports and once
//! with `-X native_stdlib=off`; the records must be equal.
//!
//! Budget: two Match interpreters, normal GC.

mod support;
#[path = "support/port_report.rs"]
mod port_report;

const REPORT: &str = r#"
import builtins, copy, dataclasses, pickle, re
from dataclasses import *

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

note('doc', repr(dataclasses.__doc__))
note('all', dataclasses.__all__)
for name, value in list(vars(dataclasses).items()):
    if name.startswith('__') and name.endswith('__') and name != '__all__':
        continue
    note('name', name, describe(value))
    if isinstance(value, type) and value.__module__ == 'dataclasses':
        note('class', name, [base.__qualname__ for base in value.__mro__], sorted(vars(value)), getattr(value, '__firstlineno__', None))
note('sentinels', repr(MISSING), MISSING.__module__, repr(KW_ONLY), KW_ONLY.__module__, repr(dataclasses._HAS_DEFAULT_FACTORY),
     dataclasses._FIELD, dataclasses._FIELD_CLASSVAR, dataclasses._FIELD_INITVAR, dataclasses._EMPTY_METADATA, dataclasses._MODULE_IDENTIFIER_RE,
     sorted(t.__name__ for t in dataclasses._ATOMIC_TYPES), type(dataclasses._ANY_MARKER).__name__, type(dataclasses._auto_docstring).__name__)
note('hash_action', [(key, action and action.__name__) for key, action in dataclasses._hash_action.items()])

@dataclass
class Point:
    x: int
    y: int = 0
    tags: list = field(default_factory=list, repr=False)
@dataclass(frozen=True, slots=True, order=True)
class Frozen:
    a: int
    b: str = 'b'
@dataclass(kw_only=True)
class Keywords:
    p: int
    _: KW_ONLY
    q: int = 1
@dataclass
class WithInit:
    total: int = field(init=False)
    start: InitVar[int] = 0
    def __post_init__(self, start):
        self.total = start * 2
note('point', Point(1), Point(1) == Point(1, 0), fields(Point), Point.__doc__, Point.__match_args__, repr(Point.__dataclass_params__))
note('frozen', Frozen(1), Frozen(1) < Frozen(2), hash(Frozen(1)) == hash(Frozen(1)), Frozen.__slots__, Frozen.__doc__,
     pickle.loads(pickle.dumps(Frozen(3))), replace(Frozen(1), b='z'), copy.deepcopy(Frozen(4)))
attempt('frozen set', lambda: setattr(Frozen(1), 'a', 2))
note('keywords', Keywords(p=1), Keywords(p=1, q=2), [f.kw_only for f in fields(Keywords)], WithInit(3), WithInit(3).total)
note('convert', asdict(Point(1, 2, [3])), astuple(Point(1, 2, [3])), is_dataclass(Point), is_dataclass(Point(1)), is_dataclass(int))
Made = make_dataclass('Made', ['a', ('b', int), ('c', int, field(default=5))], namespace={'double': lambda self: self.a * 2})
note('make', Made(1, 2), Made(1, 2).double(), Made.__module__, fields(Made)[0].type, Made.__doc__)
attempt('mutable default', lambda: make_dataclass('Bad', [('a', list, [])]))
attempt('non-default after default', lambda: dataclass(type('C', (), {'__annotations__': {'a': int, 'b': int}, 'a': 1})))
attempt('replace init var', lambda: replace(WithInit(1), total=5))
note('field', repr(field(default=1)), Field.__slots__ if hasattr(Field, '__slots__') else None, FrozenInstanceError.__mro__[1].__name__)
import reprlib
note('recursive', reprlib.recursive_repr is dataclasses.recursive_repr)

builtins.PORT_REPORT = out
"#;

#[test]
fn the_port_reports_what_the_source_reports() {
    port_report::assert_ports_match_sources(REPORT);
}
