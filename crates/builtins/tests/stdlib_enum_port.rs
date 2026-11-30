//! The `enum` port (docs/roadmap/stdlib-in-rust.md, P1 item 4) against `enum.py`.
//!
//! One program exercises the module's surface (names, class namespaces in order, docstrings,
//! static attributes) and its behavior (every hook of a class body, lookups, errors with their
//! context, flags and boundaries, the functional API, `_simple_enum`, pickling, `dir()`),
//! recording one line per observation. It runs once with the port and once with
//! `-X native_stdlib=off`; the records must be equal. The only expected difference, a ported
//! function being a builtin, is normalized in the program.
//!
//! Budget: two Match interpreters, normal GC.

mod support;
#[path = "support/port_report.rs"]
mod port_report;

const REPORT: &str = r#"
import builtins, copy, pickle, sys
import enum
from enum import (Enum, IntEnum, StrEnum, Flag, IntFlag, ReprEnum, auto, unique, verify,
                  member, nonmember, FlagBoundary, STRICT, CONFORM, EJECT, KEEP,
                  CONTINUOUS, NAMED_FLAGS, UNIQUE, EnumType, EnumDict)

out = []
def note(*parts):
    out.append(' | '.join(str(p) for p in parts))

def attempt(label, function):
    try:
        note(label, 'ok', repr(function()))
    except BaseException as error:
        context = error.__context__
        note(label, 'raised', type(error).__name__, str(error),
             type(context).__name__ if context is not None else None,
             error.__suppress_context__)

# The module's surface.
note('dir', dir(enum))
note('__all__', enum.__all__)
for name in sorted(vars(enum)):
    if name.startswith('__'):
        continue
    value = getattr(enum, name)
    kind = type(value).__name__
    note('name', name, 'function' if kind == 'builtin_function_or_method' else kind)
    if isinstance(value, type):
        note('class', name, value.__module__, value.__qualname__, type(value).__name__,
             [base.__qualname__ for base in value.__mro__], list(vars(value)), repr(value.__doc__),
             getattr(value, '__firstlineno__', None), value.__static_attributes__ if '__static_attributes__' in vars(value) else None)
note('members', list(FlagBoundary), list(enum.EnumCheck), STRICT, KEEP, UNIQUE.value)

# Class bodies with every hook.
calls = []
class Color(Enum):
    RED = 1
    GREEN = 2
    BLUE = 3
    CRIMSON = 1
    def describe(self):
        return self.name.lower()
    @classmethod
    def _missing_(cls, value):
        calls.append(('missing', value))
        if value == 'red':
            return cls.RED
        return None
note('Color', list(Color), Color.CRIMSON, Color(1), Color['GREEN'], Color.RED.describe(),
     len(Color), list(Color.__members__), Color('red'), calls, repr(Color), str(Color.RED),
     format(Color.RED), f'{Color.BLUE:>10}', hash(Color.RED) == hash('RED'), dir(Color), dir(Color.RED),
     Color.RED in Color, 1 in Color, 4 in Color, list(reversed(Color)), Color.RED.value, Color.RED.name)
attempt('missing value', lambda: Color(7))
attempt('bad missing', lambda: type('X', (Enum,), {})(1))
attempt('reassign', lambda: setattr(Color, 'RED', 5))
attempt('delete', lambda: delattr(Color, 'RED'))
attempt('extend', lambda: type('More', (Color,), {'X': 4}))
import types as _types
sys.modules[__name__] = _types.SimpleNamespace(Color=Color)
note('pickle', pickle.loads(pickle.dumps(Color.GREEN)) is Color.GREEN, copy.copy(Color.RED) is Color.RED,
     copy.deepcopy(Color.RED) is Color.RED, Color.RED.__reduce_ex__(4))

class Planet(Enum):
    MERCURY = (3.303e+23, 2.4397e6)
    EARTH = (5.976e+24, 6.37814e6)
    def __init__(self, mass, radius):
        calls.append(('init', self._name_, mass, radius))
        self.mass = mass
        self.radius = radius
note('Planet', list(Planet), Planet.EARTH.mass, Planet((5.976e+24, 6.37814e6)), calls[-2:])

class Coordinate(bytes, Enum):
    def __new__(cls, value, label):
        obj = bytes.__new__(cls, [value])
        obj._value_ = value
        obj.label = label
        calls.append(('new', value, label))
        return obj
    PX = (0, 'P.X')
    PY = (1, 'P.Y')
note('Coordinate', [m.name for m in Coordinate], Coordinate(1).name, Coordinate.PX.label, Coordinate.PX == b'\x00', calls[-2:])

class Auto(Enum):
    _ignore_ = 'tmp'
    tmp = 5
    def _generate_next_value_(name, start, count, last_values):
        calls.append(('gnv', name, start, count, last_values))
        return name * 2
    A = auto()
    B = auto()
    C = 'c'
    D = auto()
note('Auto', list(Auto), [m.value for m in Auto], calls[-3:], 'tmp' in vars(Auto))

class Ordered(Enum):
    _order_ = 'A B'
    A = 1
    B = 2
attempt('bad order', lambda: type(Enum)('Bad', (Enum,), type(Enum).__prepare__('Bad', (Enum,)) | {}))
def bad_order():
    class Bad(Enum):
        _order_ = 'B A'
        A = 1
        B = 2
attempt('order mismatch', bad_order)
def sunder():
    class Bad(Enum):
        _bogus_ = 1
attempt('sunder', sunder)
def twice():
    class Bad(Enum):
        A = 1
        A = 2
attempt('twice', twice)

class Shape(IntEnum):
    SQUARE = 2
    CIRCLE = 3
note('IntEnum', Shape.SQUARE + 1, str(Shape.CIRCLE), repr(Shape.CIRCLE), format(Shape.SQUARE, '03d'),
     Shape(3), Shape.SQUARE == 2, isinstance(Shape.SQUARE, int), Shape.__members__['CIRCLE'])

class Mode(StrEnum):
    READ = auto()
    WRITE = 'w'
note('StrEnum', list(Mode), Mode.READ + '!', str(Mode.READ), repr(Mode.WRITE), Mode('w'), Mode.READ.upper())
attempt('StrEnum bad', lambda: StrEnum('Bad', {'A': 1}))

class Perm(Flag):
    R = 4
    W = 2
    X = 1
    RWX = 7
note('Flag', list(Perm), Perm.R | Perm.W, repr(Perm.R | Perm.W), str(Perm.R | Perm.X), ~Perm.R, Perm(0),
     Perm.RWX, list(Perm.RWX), len(Perm.RWX), Perm.R in Perm.RWX, bool(Perm(0)), Perm(6), Perm.R & Perm.W,
     Perm.R ^ Perm.RWX, list(Perm.__members__), Perm._flag_mask_, Perm._all_bits_, Perm._singles_mask_,
     Perm._boundary_, dir(Perm))
attempt('Flag strict', lambda: Perm(8))
attempt('Flag combine', lambda: Perm.R | 1)

class Number(IntFlag):
    ONE = 1
    TWO = 2
    FOUR = 4
note('IntFlag', Number.ONE | 8, repr(Number.ONE | 8), Number(9), ~Number.ONE, Number.ONE | Number.TWO,
     str(Number.TWO), format(Number.FOUR), Number.ONE + 1, Number(-1), Number._boundary_)

class Conform(Flag, boundary=CONFORM):
    A = 1
    B = 2
class Eject(Flag, boundary=EJECT):
    A = 1
    B = 2
note('boundaries', Conform(7), Eject(7), type(Eject(7)).__name__)

class Negative(Flag):
    A = 1
    B = 2
    ALL = -1
note('negative', Negative.ALL, list(Negative))

note('functional', list(Enum('Animal', 'ANT BEE CAT')), list(Enum('Pet', [('DOG', 5), ('EMU', 6)])),
     list(IntEnum('Size', {'S': 1, 'M': 2})), Enum('Animal', 'ANT BEE', module=__name__).__module__)
note('functional module', Enum('Answer', 'A B').__module__, IntEnum('Size2', 'S M').__module__)
attempt('no members', lambda: Enum('Empty'))

attempt('unique', lambda: unique(Color))
attempt('verify', lambda: verify(CONTINUOUS)(Enum('Gap', [('A', 1), ('C', 3)])))

class Holder(Enum):
    KEPT = nonmember(3)
    FORCED = member(lambda: 1)
    @enum.property
    def kind(self):
        return 'k'
note('member/nonmember', [m.name for m in Holder], Holder.KEPT, Holder.FORCED.value(), Holder.FORCED.kind)

class Named(Enum):
    name = 1
    value = 2
note('name/value members', Named.name, Named.value.value, Named.name.name)

@enum._simple_enum(IntEnum)
class Simple:
    A = 1
    B = 2
    C = 2
note('simple', list(Simple), Simple(2), Simple.C, Simple.__doc__, list(vars(Simple)))
enum._test_simple_enum(Simple, Simple)

class SubDict(EnumDict):
    pass
d = SubDict('X')
d['A'] = 1
d['_ignore_'] = 'B'
d.update({'C': 3}, D=4)
note('EnumDict', d.member_names, dict(d), d._last_values)

note('signature', str(__import__('inspect').signature(Color)), str(__import__('inspect').signature(Enum)))
note('meta', EnumType.__name__, enum.EnumMeta is EnumType, enum._EnumDict is EnumDict, bool(Color))
note('bin', enum.bin(10), enum.bin(~10), enum.show_flag_values(13))

class Glob(IntFlag):
    G1 = 1
    G2 = 2
enum.global_enum(Glob)
note('global', repr(Glob.G1 | Glob.G2), str(Glob.G1))


def fresh_module(name):
    """`name` imported anew next to the cached module, which is restored afterwards."""
    saved = sys.modules.pop(name)
    try:
        return __import__(name)
    finally:
        sys.modules[name] = saved

fresh = fresh_module('enum')
note('fresh identity', fresh is enum, fresh.Enum is Enum, fresh.EnumType is EnumType, fresh.STRICT is STRICT)
class OldFlag(enum.Flag):
    R = 1
    G = 2
class NewFlag(fresh.Flag):
    R = 1
    G = 2
note('fresh flags', OldFlag(3), NewFlag(3), type(OldFlag).__module__, type(NewFlag) is fresh.EnumType,
     OldFlag._boundary_ is enum.STRICT, NewFlag._boundary_ is fresh.STRICT)
attempt('old flag bad', lambda: OldFlag(8))
attempt('new flag bad', lambda: NewFlag(8))
class NewKeep(fresh.IntFlag):
    A = 1
note('fresh keep', NewKeep(9), ~NewKeep.A, NewKeep(9) in NewKeep)
class NewAuto(fresh.Enum):
    A = fresh.auto()
    B = fresh.auto()
    C = fresh.nonmember(5)
    @fresh.member
    def D(self):
        return 1
note('fresh auto', list(NewAuto)[:2], NewAuto.C, NewAuto.D.value.__name__, isinstance(NewAuto.A, fresh.Enum),
     isinstance(NewAuto.A, enum.Enum))
note('fresh functional', list(fresh.Enum('Fn', 'X Y')), fresh.Enum('Fn', 'X Y').__module__,
     list(fresh.IntFlag('Bits', 'P Q')), fresh.Enum('Fn', 'X')['X'] is not None)
note('fresh checks', fresh.EnumCheck is not enum.EnumCheck, fresh.UNIQUE in fresh.EnumCheck,
     fresh.verify(fresh.UNIQUE)(NewAuto) is NewAuto)
attempt('fresh missing value', lambda: NewAuto(42))
attempt('fresh extend', lambda: type('Ext', (NewAuto,), {}))
note('old still', list(Color), Color(1), OldFlag.R | OldFlag.G)

builtins.PORT_REPORT = out
"#;

#[test]
fn the_port_reports_what_the_source_reports() {
    port_report::assert_ports_match_sources(REPORT);
}
