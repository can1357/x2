//! The `functools`, `collections`, `operator`, `keyword` and `reprlib` ports against their
//! sources.
//!
//! One program records the modules' surfaces (every name in namespace order with its kind or
//! value, the classes, `__all__`, docstrings), the lazy `copy`/`heapq` imports, the
//! `collections.abc` alias, and behavior: `partial` and `Placeholder`, `partialmethod`,
//! `lru_cache` and its `CacheInfo`, `cache`, `total_ordering`, `cmp_to_key`, `reduce`,
//! `update_wrapper`, `singledispatch` over ABCs, `singledispatchmethod`, `cached_property`;
//! `namedtuple` (defaults, rename, errors, `__module__`), `Counter`, `ChainMap`, the `User*`
//! classes, `OrderedDict`, `deque`, `defaultdict`; `operator`'s aliases and getters,
//! `keyword`'s predicates, `reprlib.repr`, `Repr` and `recursive_repr`. It runs once with the
//! ports and once with `-X native_stdlib=off`; the records must be equal.
//!
//! Budget: two Match interpreters, normal GC.

mod support;
#[path = "support/port_report.rs"]
mod port_report;

const REPORT: &str = r#"
import builtins, sys
import collections, functools, operator, keyword, reprlib
import _collections_abc

out = []
def note(*parts):
    out.append(' | '.join(str(p) for p in parts))

def attempt(label, function):
    try:
        note(label, 'ok', repr(function()))
    except BaseException as error:
        note(label, 'raised', type(error).__name__, str(error))

def describe(value):
    kind = type(value).__name__
    if kind == 'builtin_function_or_method':
        return 'builtin'
    if isinstance(value, (int, str, bytes, float, tuple, type(None))):
        return kind + ' ' + repr(value)
    if kind == 'function':
        return 'function %s %s' % (value.__qualname__, value.__code__.co_firstlineno)
    return kind

def surface(module):
    note('doc', module.__name__, repr(module.__doc__))
    note('all', module.__name__, module.__all__)
    for name, value in list(vars(module).items()):
        if name.startswith('__') and name.endswith('__') and name != '__all__':
            continue
        note('name', module.__name__, name, describe(value))
        if isinstance(value, type) and value.__module__ == module.__name__:
            note('class', name, value.__qualname__, type(value).__name__,
                 [base.__qualname__ for base in value.__mro__], list(vars(value)), repr(value.__doc__),
                 getattr(value, '__firstlineno__', None), sorted(getattr(value, '__abstractmethods__', ())))

surface(functools)
surface(collections)
surface(operator)
surface(keyword)
surface(reprlib)
note('lazy', type(vars(collections)['_copy']).__name__, type(vars(collections)['_nlargest']).__name__)
note('abc', collections.abc is _collections_abc, sys.modules['collections.abc'] is _collections_abc,
     issubclass(collections.deque, _collections_abc.MutableSequence))

# functools
def add(a, b, c=0):
    'adds'
    return a + b + c
p = functools.partial(add, 1, c=5)
note('partial', p(2), p.args, p.keywords, type(p).__name__, functools.partial(add, functools.Placeholder, 2)(1),
     repr(functools.Placeholder))
class Cell:
    def __init__(self):
        self.value = 0
    def set(self, value, extra=0):
        self.value = value + extra
    set_ten = functools.partialmethod(set, 10)
cell = Cell(); cell.set_ten(extra=1)
note('partialmethod', cell.value, repr(Cell.__dict__['set_ten']).startswith('functools.partialmethod('))
@functools.lru_cache(maxsize=2)
def square(x):
    return x * x
[square(i % 3) for i in range(7)]
info = square.cache_info()
note('lru', info, type(info).__name__, type(info).__module__, type(info)._fields, square.cache_parameters(),
     square.__wrapped__.__name__, square.__name__, square.__doc__)
square.cache_clear()
note('lru cleared', square.cache_info())
@functools.cache
def fib(n):
    return n if n < 2 else fib(n - 1) + fib(n - 2)
note('cache', fib(30), fib.cache_info().hits > 0)
@functools.total_ordering
class Version:
    def __init__(self, v): self.v = v
    def __eq__(self, other): return self.v == other.v
    def __lt__(self, other): return self.v < other.v
note('total_ordering', Version(1) <= Version(2), Version(3) >= Version(2), Version(1) > Version(2),
     Version.__le__.__name__, Version.__ge__.__qualname__)
attempt('total_ordering none', lambda: functools.total_ordering(type('N', (), {})))
note('cmp_to_key', sorted([3, 1, 2], key=functools.cmp_to_key(lambda a, b: b - a)))
note('reduce', functools.reduce(lambda a, b: a * b, range(1, 6)), functools.reduce(lambda a, b: a + b, [], 7))
attempt('reduce empty', lambda: functools.reduce(lambda a, b: a, []))
def wrapper(*args):
    return add(*args)
functools.update_wrapper(wrapper, add)
note('wraps', wrapper.__name__, wrapper.__doc__, wrapper.__wrapped__ is add, functools.WRAPPER_ASSIGNMENTS)
@functools.singledispatch
def kind(arg):
    return 'object'
@kind.register
def _(arg: int):
    return 'int'
@kind.register(_collections_abc.Sequence)
def _(arg):
    return 'sequence'
note('singledispatch', kind(1), kind('s'), kind([1]), kind(1.5), kind(True), sorted(t.__name__ for t in kind.registry),
     kind.dispatch(tuple).__name__)
class Shape:
    @functools.singledispatchmethod
    def area(self, arg):
        return 'any'
    @area.register
    def _(self, arg: int):
        return 'int'
note('singledispatchmethod', Shape().area(3), Shape().area('x'))
class Lazy:
    calls = 0
    @functools.cached_property
    def value(self):
        Lazy.calls += 1
        return 42
lazy = Lazy()
note('cached_property', lazy.value, lazy.value, Lazy.calls, 'value' in vars(lazy), Lazy.value.attrname)
class Slotted:
    __slots__ = ()
    @functools.cached_property
    def value(self):
        return 1
attempt('cached_property slots', lambda: Slotted().value)

# collections
Point = collections.namedtuple('Point', 'x y', defaults=[0])
pt = Point(1)
note('namedtuple', pt, Point._fields, Point._field_defaults, pt._asdict(), pt._replace(x=5), Point._make([3, 4]),
     Point.__module__, Point.x.__doc__, Point.__new__.__defaults__, Point.__match_args__)
note('rename', collections.namedtuple('R', ['a', 'def', 'a'], rename=True)._fields)
attempt('namedtuple bad', lambda: collections.namedtuple('B', ['1x']))
counter = collections.Counter('abracadabra')
note('counter', counter.most_common(2), sorted(counter.elements())[:4], counter + collections.Counter('aaz'),
     counter - collections.Counter('aaaaaaa'), +collections.Counter({'a': -1, 'b': 2}), counter.total(), repr(counter)[:20])
chain = collections.ChainMap({'a': 1}, {'a': 2, 'b': 3})
note('chainmap', chain['a'], chain['b'], dict(chain.new_child({'c': 4})), repr(chain), list(chain.parents.maps))
ud = collections.UserDict(a=1); ud['b'] = 2
ul = collections.UserList([3, 1, 2]); ul.sort()
us = collections.UserString('abc')
note('user', ud, ud.copy(), type(ud.copy()).__name__, ul, ul * 2, us.upper(), us[1:], type(us + 'd').__name__)
note('lazy after copy', type(vars(collections)['_copy']).__name__)
od = collections.OrderedDict(a=1, b=2); od.move_to_end('a')
note('ordereddict', list(od), type(od).__module__, collections.OrderedDict is collections.OrderedDict)
note('deque', collections.deque([1, 2, 3], maxlen=2), collections.defaultdict(list)['x'])

# operator, keyword, reprlib
note('operator', operator.__lt__ is operator.lt, operator.invert is operator.inv, operator._abs is abs,
     operator.itemgetter(1, 0)('ab'), operator.attrgetter('real')(3), operator.methodcaller('upper')('x'),
     operator.index(5), operator.length_hint([1, 2]), operator.call(len, 'ab'))
attempt('operator index', lambda: operator.index(1.5))
note('keyword', keyword.iskeyword('if'), keyword.iskeyword('match'), keyword.issoftkeyword('match'),
     keyword.kwlist[:3], keyword.softkwlist, type(keyword.iskeyword).__name__)
r = reprlib.Repr(maxlist=2)
note('reprlib', reprlib.repr(list(range(100))), r.repr([1, 2, 3]), type(reprlib.aRepr).__name__,
     reprlib.repr.__self__ is reprlib.aRepr, reprlib.repr('x' * 100))
class Node:
    def __init__(self):
        self.children = [self]
    @reprlib.recursive_repr()
    def __repr__(self):
        return 'Node(%r)' % self.children
note('recursive_repr', repr(Node()), Node.__repr__.__name__, Node.__repr__.__wrapped__.__qualname__)


def fresh(name, blocked):
    """`name` imported anew while `sys.modules` blocks `blocked`, as `import_fresh_module` does."""
    saved = {n: sys.modules.pop(n, None) for n in [name] + blocked}
    try:
        for b in blocked:
            sys.modules[b] = None
        return __import__(name)
    finally:
        for n, m in saved.items():
            if m is None:
                sys.modules.pop(n, None)
            else:
                sys.modules[n] = m
py_operator = fresh('operator', ['_operator'])
note('blocked _operator', type(py_operator.add).__name__, py_operator.add(1, 2), py_operator.__lt__ is py_operator.lt)
py_functools = fresh('functools', ['_functools'])
note('blocked _functools', type(py_functools.partial).__module__, type(py_functools.reduce).__name__, py_functools.reduce(lambda a, b: a + b, [1, 2, 3]))
py_collections = fresh('collections', ['_collections'])
note('blocked _collections', py_collections.OrderedDict.__module__, type(py_collections._count_elements).__name__)


def fresh_module(name):
    """`name` imported anew next to the cached module, which is restored afterwards."""
    saved = sys.modules.pop(name)
    try:
        return __import__(name)
    finally:
        sys.modules[name] = saved

fresh_f = fresh_module('functools')
note('fresh functools', fresh_f is functools, fresh_f.partial is functools.partial, fresh_f.reduce is functools.reduce,
     fresh_f.WRAPPER_ASSIGNMENTS == functools.WRAPPER_ASSIGNMENTS, fresh_f._CacheInfo is functools._CacheInfo)
@fresh_f.lru_cache(maxsize=4)
def doubled(x):
    return 2 * x
doubled(1); doubled(1)
note('fresh lru', doubled.cache_info(), type(doubled.cache_info()) is fresh_f._CacheInfo)
@fresh_f.total_ordering
class FreshOrder:
    def __init__(self, v): self.v = v
    def __eq__(self, other): return self.v == other.v
    def __lt__(self, other): return self.v < other.v
note('fresh ordering', FreshOrder(1) >= FreshOrder(0), FreshOrder.__ge__ is fresh_f._ge_from_lt)
@fresh_f.singledispatch
def shown(arg):
    return 'object'
@shown.register
def _(arg: int):
    return 'int'
note('fresh dispatch', shown(1), shown('x'), fresh_f.cached_property is not functools.cached_property)
fresh_c = fresh_module('collections')
Pair = fresh_c.namedtuple('Pair', 'a b')
note('fresh collections', fresh_c.OrderedDict is collections.OrderedDict, Pair(1, 2), Pair.__module__,
     fresh_c.Counter('aab').most_common(1), fresh_c.Counter is not collections.Counter)

builtins.PORT_REPORT = out
"#;

#[test]
fn the_ports_report_what_the_sources_report() {
    port_report::assert_ports_match_sources(REPORT);
}
