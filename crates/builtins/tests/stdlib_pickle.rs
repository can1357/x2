//! `_pickle` against `CPython` 3.15.2: byte-identical `dumps` output and `loads` results.
//!
//! By-design budget: three Match-driver interpreters. The checks program pickles a matrix of
//! objects over protocols 0-5 and compares the bytes (or a SHA-1 of long output) with the
//! C pickler's; it also covers malformed input, error messages and notes, `Pickler` and
//! `Unpickler` hooks (`persistent_id`, `persistent_load`, `dispatch_table`,
//! `reducer_override`, `find_class`), memo proxies, file reading with and without `peek`,
//! framing, out-of-band `PickleBuffer`s and the copyreg extension registry. One small
//! program that only imports `_pickle` runs under GC stress; a third checks 3.15's
//! private-name mangling of global names.

mod support;

use objects::dict::Dict;
use objects::{Gc, dict, intern};
use vm::{VmThread, call, function};

fn execute(gc_stress: bool, source: &str) {
    let mut interp = support::start(support::config(vm::Driver::Match, false, gc_stress));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm::import::register_native(vm, "_pickle", builtins::stdlib::pickle::init);
    run(vm, source);
}

fn run(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<pickle test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::exact(globals).expect("dict");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("name key");
    let name = intern::intern_static(&mut vm.rt, "__main__").expect("module name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("module name");
    let func = function::new(vm, code, globals, vm.builtins()).expect("function");
    call::run_with_locals(vm, func, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn pickle_matches_cpython() {
    execute(false, CHECKS);
}

#[test]
fn pickled_graphs_survive_gc_stress() {
    execute(true, STRESS);
}

#[test]
fn private_global_names_are_mangled() {
    execute(false, MANGLED);
}

const MANGLED: &str = r"
import _pickle, pickle, sys, types
m = types.ModuleType('mangled')
sys.modules['mangled'] = m
exec('''
class A:
    class __B:
        class __C:
            pass
    class __dunder__:
        pass
class _:
    class __D:
        pass
''', m.__dict__)
B = m.A._A__B
C = B._B__C
objects = (B, C, m.A.__dunder__, m._.__dict__['__D'])
for proto in (0, 2, 4, 5):
    for obj in objects:
        data = _pickle.dumps(obj, proto)
        assert data == pickle._dumps(obj, proto), (proto, obj)
        assert pickle.loads(data) is obj
assert [_pickle.dumps(obj, 0) for obj in objects] == [
    b'c__builtin__\ngetattr\np0\n(cmangled\nA\nV_A__B\np1\ntRp2\n.',
    b'c__builtin__\ngetattr\np0\n(g0\n(cmangled\nA\nV_A__B\np1\ntRV_B__C\np2\ntRp3\n.',
    b'c__builtin__\ngetattr\np0\n(cmangled\nA\nV__dunder__\np1\ntRp2\n.',
    b'c__builtin__\ngetattr\np0\n(cmangled\n_\nV__D\np1\ntRp2\n.',
]
assert [_pickle.dumps(obj, 4) for obj in objects] == [
    b'\x80\x04\x95\x17\x00\x00\x00\x00\x00\x00\x00\x8c\x07mangled\x94\x8c\x07A._A__B\x94\x93\x94.',
    b'\x80\x04\x95\x1d\x00\x00\x00\x00\x00\x00\x00\x8c\x07mangled\x94\x8c\rA._A__B._B__C\x94\x93\x94.',
    b'\x80\x04\x95\x1c\x00\x00\x00\x00\x00\x00\x00\x8c\x07mangled\x94\x8c\x0cA.__dunder__\x94\x93\x94.',
    b'\x80\x04\x95\x15\x00\x00\x00\x00\x00\x00\x00\x8c\x07mangled\x94\x8c\x05_.__D\x94\x93\x94.',
]
";

const CHECKS: &str = r#"
import sys, types, io, pickle, _pickle, copyreg, collections, functools
from pickle import PickleBuffer
SRC = '''
import copyreg
class Plain:
    def __init__(self, a=1):
        self.a = a
    def __eq__(self, other):
        return type(self) is type(other) and self.__dict__ == other.__dict__
class Slotted:
    __slots__ = ('x', 'y')
    def __init__(self):
        self.x = 1
        self.y = [2]
class Reduced:
    def __init__(self, v):
        self.v = v
    def __reduce__(self):
        return (Reduced, (self.v,), {'extra': 3})
class NewArgs:
    def __new__(cls, a, b=0):
        self = object.__new__(cls)
        self.ab = (a, b)
        return self
    def __getnewargs_ex__(self):
        return (self.ab[0],), {'b': self.ab[1]}
class NewArgs2(int):
    pass
class State:
    def __getstate__(self):
        return ('s', 1)
    def __setstate__(self, st):
        self.st = st
class Outer:
    class Inner:
        pass
class ListSub(list):
    pass
class DictSub(dict):
    pass
class StrReduce:
    def __reduce__(self):
        return 'GLOBAL_VALUE'
GLOBAL_VALUE = StrReduce()
class Ext:
    pass
def func():
    pass
'''
m = types.ModuleType('pkmod')
sys.modules['pkmod'] = m
exec(SRC, m.__dict__)
results = []
def record(label, thunk):
    try:
        value = thunk()
    except BaseException as e:
        value = '%s: %s' % (type(e).__name__, e)
    results.append((label, value))

shared = [1, 2]
rec = []
rec.append(rec)
d_rec = {}
d_rec['self'] = d_rec
OBJS = [
    None, True, False, 0, 1, -1, 255, 256, 65535, 65536, 2**31 - 1, -2**31, 2**31, 2**63,
    -2**100, 10**30, 0.0, -1.5, 1e300, float('inf'), 1/3,
    '', 'abc', '\xe9t\xe9', '\u20ac', 'a\nb\\c', '\ud800x', 'x' * 300,
    b'', b'abc', b'\x00\xff' * 200, bytearray(b'ba'), bytearray(),
    (), (1,), (1, 2), (1, 2, 3), (1, 2, 3, 4), [], [1, 'a', None], {}, {'a': 1, 2: [3]},
    set(), {1, 2, 3}, frozenset(), frozenset({'q'}), [shared, shared], rec, d_rec,
    ((shared,), shared), len, functools.reduce, collections.OrderedDict, type(None), type(...),
    type(NotImplemented), ..., NotImplemented, int, object,
    m.Plain(5), m.Slotted(), m.Reduced([1]), m.NewArgs(4, b=5), m.NewArgs2(7), m.State(),
    m.Outer.Inner, m.Outer.Inner(), m.ListSub([1, 2]), m.DictSub(k=1), m.GLOBAL_VALUE, m.func,
    complex(1, 2), range(1, 10, 2), list(range(2500)), {i: str(i) for i in range(1100)},
    set(range(1200)), frozenset(range(1100)), 'y' * 70000, b'z' * 70000,
    collections.deque([1, 2]), slice(1, 2),
]
for index, obj in enumerate(OBJS):
    for proto in range(6):
        record('dumps %d/%d' % (index, proto), lambda: pickle.dumps(obj, proto))
        def roundtrip():
            out = pickle.loads(pickle.dumps(obj, proto))
            if hasattr(out, '__dict__') and not isinstance(out, type):
                return repr(out)[:200], sorted(vars(out).items())
            return repr(out)[:200] if obj is not rec and obj is not d_rec else repr(out)
        record('loads %d/%d' % (index, proto), roundtrip)
    record('fix_imports %d' % index, lambda: pickle.dumps(obj, 2, fix_imports=False))

# Error messages.
class Unpicklable:
    def __reduce__(self):
        raise TypeError('nope')
class BadReduce:
    def __reduce__(self):
        return 42
class ShortReduce:
    def __reduce__(self):
        return (list,)
for proto in (0, 2, 4, 5):
    record('lambda %d' % proto, lambda: pickle.dumps(lambda: 0, proto))
    record('unpicklable %d' % proto, lambda: pickle.dumps(Unpicklable(), proto))
    record('bad reduce %d' % proto, lambda: pickle.dumps(BadReduce(), proto))
    record('short reduce %d' % proto, lambda: pickle.dumps(ShortReduce(), proto))
    record('nested %d' % proto, lambda: pickle.dumps([{'k': (BadReduce(),)}], proto))
    record('generator %d' % proto, lambda: pickle.dumps((x for x in ()), proto))
def notes(thunk):
    try:
        thunk()
    except BaseException as e:
        return (type(e).__name__, str(e), getattr(e, '__notes__', None))
record('notes', lambda: notes(lambda: pickle.dumps([{'k': (BadReduce(),)}], 4)))
record('notes2', lambda: notes(lambda: pickle.dumps({'a': [lambda: 0]}, 2)))
record('proto big', lambda: pickle.dumps(1, 6))
record('proto -1', lambda: pickle.dumps(1, -1))
record('proto -2', lambda: pickle.dumps(1, -2))
record('proto str', lambda: pickle.dumps(1, 'x'))
record('dumps args', lambda: pickle.dumps(1, 2, 3))
record('dumps none', lambda: pickle.dumps())
record('Pickler none', lambda: pickle.Pickler())
record('Pickler file', lambda: pickle.Pickler(1))
record('loads none', lambda: pickle.loads())
record('loads str', lambda: pickle.loads('abc'))
record('buffer callback proto', lambda: pickle.dumps(1, 4, buffer_callback=list))
BAD = [b'', b'\x80', b'\x80\x06K\x01.', b'K\x01', b'(.', b'0', b'a', b'K\x01K\x02s.', b'z', b'\xff',
       b"'", b'h\x05.', b'g7\n.', b'I12x\n.', b'S"abc\n.', b'S\'a"\n.', b'X\x05\x00\x00\x00ab.',
       b'(K\x01d.', b'Ntb.', b'c__builtin__\nnope\n.', b'\x8c\x03os.\x8c\x04nope\x93.',
       b'\x8c\x01x\x8c\x01y\x93.', b'K\x01\x93.', b'P1\n.', b'\x82\x01.', b'\x97.', b'K\x01\x98.',
       b'\x80\x04\x95\x05\x00\x00\x00\x00\x00\x00\x00K\x01', b'(K\x01K\x02\x81.', b'K\x01)\x81.',
       b'cbuiltins\nint\nK\x01\x81.', b'I1\n.', b'I0\n.', b'I00\n.', b'I-5\n.', b'L12L\n.', b'F1.5\n.',
       b'F1.5x\n.', b'S\'ab\'\n.', b'V\\u20ac\n.', b']K\x01a.', b'(K\x01K\x02l.', b'}(K\x01K\x02u.',
       b'(K\x01K\x02t.', b'\x8f(K\x01\x90.', b'(K\x01\x91.', b'K\x010K\x02.', b'(K\x011.', b'K\x012\x86.',
       b'K\x01p3\ng3\n.', b'K\x01\x94h\x00.', b'\x8a\x02\xff\x7f.', b'\x8b\xff\xff\xff\xff.',
       b'\x80\x02c__builtin__\nxrange\n.', b'\x80\x02cUserDict\nUserDict\n.', b'\x80\x02cexceptions\nStandardError\n.',
       b'U\x03abc.', b'T\x02\x00\x00\x00hi.', b'C\x02hi.', b'\x96\x02\x00\x00\x00\x00\x00\x00\x00hi.',
       b'(cpkmod\nPlain\no.', b'(I3\nipkmod\nPlain\n.', b'cpkmod\nOuter.Inner\n.',
       b'\x80\x04\x8c\x05pkmod\x8c\x0bOuter.Inner\x93.', b'\x80\x04\x8c\x05pkmod\x8c\x0bOuter.Nope.\x93.',
       b'cpkmod\nPlain\n)\x81}\x8c\x01a\x8c\x01b\x87b.', b'cpkmod\nPlain\n)\x81(N}t.',
       b'cpkmod\nPlain\n)\x81K\x01b.', b'cpkmod\nPlain\n)\x81(N\x8c\x01q}tb.', b'\x80\x05K\x01K\x02e.',
       b'K\x01K\x02u.', b'(K\x01e.', b'}(K\x01u.', b'N(K\x01u.', b'NK\x01K\x02s.', b'N(K\x01\x90.']
for index, data in enumerate(BAD):
    record('bad %d' % index, lambda: repr(pickle.loads(data)))
    record('bad enc %d' % index, lambda: repr(pickle.loads(data, encoding='latin1')))
    record('bad bytes %d' % index, lambda: repr(pickle.loads(data, encoding='bytes')))
record('py2 str', lambda: pickle.loads(b'U\x03\xe9ab.', encoding='latin1'))
record('py2 str ascii', lambda: pickle.loads(b'U\x03\xe9ab.'))
record('py2 str errors', lambda: pickle.loads(b'U\x03\xe9ab.', errors='replace'))
record('loads kw', lambda: pickle.loads(b'K\x01.', fix_imports=False, encoding='a', errors='b', buffers=None))
record('loads extra', lambda: pickle.loads(b'K\x01.trailing'))
record('loads memoryview', lambda: pickle.loads(memoryview(b'K\x05.')))
record('loads bytearray', lambda: pickle.loads(bytearray(b'K\x05.')))

# Picklers and unpicklers with files and hooks.
class PersistentPickler(pickle.Pickler):
    def persistent_id(self, obj):
        if isinstance(obj, str) and obj.startswith('ext:'):
            return obj[4:]
        return None
class PersistentUnpickler(pickle.Unpickler):
    def persistent_load(self, pid):
        return ('loaded', pid)
for proto in range(6):
    def persistent():
        f = io.BytesIO()
        PersistentPickler(f, proto).dump(['ext:one', 'plain', ('ext:two',)])
        data = f.getvalue()
        return data, PersistentUnpickler(io.BytesIO(data)).load()
    record('persistent %d' % proto, persistent)
    record('no persistent_load %d' % proto,
           lambda: pickle.loads(persistent()[0]))
def attr_hooks():
    f = io.BytesIO()
    p = pickle.Pickler(f, 2)
    p.persistent_id = lambda obj: 'X' if obj == 7 else None
    p.dump([7, 8])
    u = pickle.Unpickler(io.BytesIO(f.getvalue()))
    u.persistent_load = lambda pid: pid * 2
    return f.getvalue(), u.load()
record('attr hooks', attr_hooks)
def dispatch_table():
    f = io.BytesIO()
    p = pickle.Pickler(f, 3)
    p.dispatch_table = {complex: lambda c: (complex, (c.imag, c.real))}
    p.dump([1+2j])
    return f.getvalue(), pickle.loads(f.getvalue())
record('dispatch_table', dispatch_table)
class ClassTable(pickle.Pickler):
    dispatch_table = copyreg.dispatch_table.copy()
    dispatch_table[m.Plain] = lambda o: (m.Plain, (o.a * 10,))
def class_table():
    f = io.BytesIO()
    ClassTable(f, 4).dump(m.Plain(3))
    return f.getvalue(), pickle.loads(f.getvalue()).a
record('class dispatch_table', class_table)
class Override(pickle.Pickler):
    def reducer_override(self, obj):
        if obj == 5:
            return (int, ('6',))
        if obj is m.Plain:
            return (getattr, (m, 'Slotted'))
        return NotImplemented
def override():
    f = io.BytesIO()
    Override(f, 5).dump([5, 4, m.Plain])
    return f.getvalue(), pickle.loads(f.getvalue())
record('reducer_override', override)
class Finder(pickle.Unpickler):
    def find_class(self, module, name):
        if name == 'Plain':
            raise pickle.UnpicklingError('forbidden %s.%s' % (module, name))
        return super().find_class(module, name)
record('find_class', lambda: Finder(io.BytesIO(pickle.dumps([len, m.Plain(1)], 2))).load())
record('find_class direct', lambda: pickle.Unpickler(io.BytesIO(b'')).find_class('os.path', 'join').__name__)
record('find_class dotted', lambda: pickle.Unpickler(io.BytesIO(b'\x80\x04.')).find_class('pkmod', 'Outer.Inner') is m.Outer.Inner)
def multi():
    f = io.BytesIO()
    p = pickle.Pickler(f, 2)
    for value in ([1], 'a', [1]):
        p.dump(value)
    p.clear_memo()
    p.dump(shared)
    p.dump(shared)
    f.seek(0)
    u = pickle.Unpickler(f)
    out = [u.load() for _ in range(5)]
    try:
        u.load()
    except EOFError as e:
        out.append(str(e))
    return f.getvalue(), out
record('multi', multi)
def memo_proxy():
    f = io.BytesIO()
    p = pickle.Pickler(f, 2)
    p.dump(shared)
    memo = p.memo
    copy = memo.copy()
    entries = sorted((v[0], repr(v[1])) for v in copy.values())
    memo.clear()
    after = len(p.memo.copy())
    p.memo = {id(shared): (9, shared)}
    p.dump(shared)
    q = pickle.Pickler(io.BytesIO())
    q.memo = p.memo
    return entries, after, f.getvalue(), type(memo).__name__, memo.__reduce__()[0]
record('memo proxy', memo_proxy)
def unpickler_memo():
    u = pickle.Unpickler(io.BytesIO(pickle.dumps([shared, 'x'], 2)))
    u.load()
    memo = u.memo.copy()
    u2 = pickle.Unpickler(io.BytesIO(b'h\x01.'))
    u2.memo = u.memo
    first = u2.load()
    u3 = pickle.Unpickler(io.BytesIO(b'h\x05.'))
    u3.memo = {5: 'five'}
    second = u3.load()
    u.memo.clear()
    return sorted(memo), first, second, u.memo.copy()
record('unpickler memo', unpickler_memo)
record('memo bad', lambda: setattr(pickle.Pickler(io.BytesIO()), 'memo', 1))
record('unpickler memo bad', lambda: setattr(pickle.Unpickler(io.BytesIO()), 'memo', 1))
record('unpickler memo key', lambda: setattr(pickle.Unpickler(io.BytesIO()), 'memo', {'a': 1}))
record('unpickler memo neg', lambda: setattr(pickle.Unpickler(io.BytesIO()), 'memo', {-1: 1}))
record('memo del', lambda: delattr(pickle.Pickler(io.BytesIO()), 'memo'))
def fast():
    f = io.BytesIO()
    p = pickle.Pickler(f, 2)
    p.fast = 1
    p.dump([shared, shared])
    return f.getvalue(), p.fast, p.bin
record('fast', fast)
def fast_recursive():
    p = pickle.Pickler(io.BytesIO(), 2)
    p.fast = True
    p.dump(rec)
record('fast recursive', fast_recursive)
record('bin', lambda: pickle.Pickler(io.BytesIO(), 0).bin)
record('dispatch_table missing', lambda: pickle.Pickler(io.BytesIO()).dispatch_table)
record('Unpickler file', lambda: pickle.Unpickler(1))
record('Unpickler none', lambda: pickle.Unpickler())
class NoInit(pickle.Unpickler):
    def __init__(self):
        pass
record('unpickler no init', lambda: NoInit().load())
class NoInitP(pickle.Pickler):
    def __init__(self):
        pass
record('pickler no init', lambda: NoInitP().dump(1))
class Reader:
    def __init__(self, data):
        self.data = data
        self.calls = []
    def read(self, n):
        self.calls.append(('read', n))
        chunk, self.data = self.data[:n], self.data[n:]
        return chunk
    def readline(self):
        self.calls.append(('readline',))
        i = self.data.find(b'\n') + 1 or len(self.data)
        chunk, self.data = self.data[:i], self.data[i:]
        return chunk
def reader(proto):
    r = Reader(pickle.dumps([1, 'abc', b'x' * 10, 2.5, (1,)], proto))
    return pickle.load(r), r.calls
for proto in range(6):
    record('reader %d' % proto, lambda: reader(proto))
class Peeker(Reader):
    def peek(self, n):
        self.calls.append(('peek', n))
        return self.data[:n]
def peeker():
    data = pickle.dumps(['a'] * 3, 4) + pickle.dumps(2, 4)
    r = Peeker(data)
    u = pickle.Unpickler(r)
    return u.load(), u.load(), r.calls
record('peeker', peeker)
class BadRead(Reader):
    def read(self, n):
        return 'str'
record('bad read', lambda: pickle.load(BadRead(b'K\x01.')))
record('truncated file', lambda: pickle.load(Reader(b'\x80\x02X\x05\x00\x00\x00ab')))
record('empty file', lambda: pickle.load(Reader(b'')))
class Writer:
    def __init__(self):
        self.chunks = []
    def write(self, data):
        self.chunks.append(bytes(data))
def writer(proto, obj):
    w = Writer()
    pickle.dump(obj, w, proto)
    return w.chunks
record('writer small', lambda: writer(4, [1, 2]))
record('writer big', lambda: [len(c) for c in writer(4, [b'x' * 100000, 'y' * 70000, list(range(30000))])])
record('writer proto 2', lambda: [len(c) for c in writer(2, list(range(30000)))])
record('dump no write', lambda: pickle.dump(1, object()))

# Protocol 5 buffers.
def oob(proto, data):
    buffers = []
    out = pickle.dumps([PickleBuffer(data), data], proto, buffer_callback=buffers.append)
    loaded = pickle.loads(out, buffers=buffers) if buffers else pickle.loads(out)
    return out, len(buffers), [type(x).__name__ for x in loaded], [bytes(x) for x in loaded]
for data in (b'abc', bytearray(b'abc')):
    for proto in (0, 2, 5):
        record('oob %s %d' % (type(data).__name__, proto), lambda: oob(proto, data))
def inband(proto):
    return pickle.dumps(PickleBuffer(bytearray(b'xy')), proto)
for proto in range(6):
    record('inband %d' % proto, lambda: inband(proto))
    record('inband bytes %d' % proto, lambda: pickle.dumps(PickleBuffer(b'xy'), proto))
def false_callback():
    out = pickle.dumps(PickleBuffer(b'abc'), 5, buffer_callback=lambda b: False)
    return out, pickle.loads(out)
record('false callback', false_callback)
record('missing buffers', lambda: pickle.loads(b'\x80\x05\x97.'))
record('few buffers', lambda: pickle.loads(b'\x80\x05\x97\x97.', buffers=[b'a']))
record('readonly buffer', lambda: pickle.loads(b'\x80\x05\x97\x98.', buffers=[bytearray(b'a')]).readonly)
record('writable buffer', lambda: pickle.loads(b'\x80\x05\x97.', buffers=[bytearray(b'a')]))
def pb_api():
    b = PickleBuffer(bytearray(b'hello'))
    raw = b.raw()
    with memoryview(b) as view:
        info = (view.readonly, view.nbytes, bytes(view))
    b.release()
    try:
        b.raw()
    except ValueError as e:
        released = str(e)
    return raw.format, raw.nbytes, info, released, PickleBuffer.__module__, PickleBuffer.__doc__
record('picklebuffer api', pb_api)
record('picklebuffer str', lambda: PickleBuffer('x'))
record('picklebuffer subclass', lambda: type('X', (PickleBuffer,), {}))
record('picklebuffer noncontig', lambda: PickleBuffer(memoryview(b'abcd')[::2]).raw())
record('noncontig dumps', lambda: pickle.dumps(PickleBuffer(memoryview(b'abcd')[::2]), 5))

# Extension registry.
def extension():
    copyreg.add_extension('pkmod', 'Ext', 300)
    try:
        out = [pickle.dumps(m.Ext, p) for p in range(6)]
        loaded = [pickle.loads(x) is m.Ext for x in out]
        copyreg.add_extension('pkmod', 'func', 70000)
        out.append(pickle.dumps(m.func, 2))
        loaded.append(pickle.loads(out[-1]) is m.func)
        copyreg.add_extension('pkmod', 'Plain', 5)
        out.append(pickle.dumps(m.Plain, 2))
        loaded.append(pickle.loads(out[-1]) is m.Plain)
        return out, loaded
    finally:
        copyreg.remove_extension('pkmod', 'Ext', 300)
        copyreg.remove_extension('pkmod', 'func', 70000)
        copyreg.remove_extension('pkmod', 'Plain', 5)
record('extension', extension)
record('unregistered ext', lambda: pickle.loads(b'\x82\x07.'))

# Type surface. The public names: x2's own private `_forking_dumps` (multiprocessing's
# fast path) is not part of it.
record('names', lambda: sorted(n for n in dir(_pickle) if not n.startswith('_')))
record('exceptions', lambda: [(c.__module__, c.__name__, c.__mro__[1].__name__) for c in
                      (pickle.PickleError, pickle.PicklingError, pickle.UnpicklingError)])
record('types', lambda: [(t.__module__, t.__qualname__) for t in (_pickle.Pickler, _pickle.Unpickler)])
record('pickler doc', lambda: _pickle.Pickler.__doc__[:60])
record('dumps doc', lambda: _pickle.dumps.__doc__[:80])
record('text sig', lambda: (_pickle.dumps.__text_signature__, _pickle.loads.__text_signature__))
record('module funcs', lambda: [pickle.dumps is _pickle.dumps, pickle.Pickler is _pickle.Pickler])
record('copy', lambda: (lambda v: (v[0] == m.Plain(2), v[1:]))(__import__('copy').deepcopy([m.Plain(2), {1: (2, [3])}, m.Slotted().y])))
record('kw protocol', lambda: pickle.dumps(obj=1, protocol=0))
record('fix_imports kw', lambda: pickle.dumps(collections.UserDict, 2, fix_imports=True))
record('sizeof', lambda: type(pickle.Pickler(io.BytesIO()).__sizeof__()).__name__)
record('pickler subclass attrs', lambda: (lambda p: (p.persistent_id(1), p.fast))(pickle.Pickler(io.BytesIO())))


import hashlib, re
def digest(value):
    text = re.sub(r' at 0x[0-9a-f]+', ' at ADDR', repr(value))
    if len(text) > 300:
        return 'sha1:' + hashlib.sha1(text.encode('utf-8', 'surrogatepass')).hexdigest()
    return text
ACTUAL = [(label, digest(value)) for label, value in results]
EXPECTED = [
    ('dumps 0/0', "b'N.'"),
    ('loads 0/0', "'None'"),
    ('dumps 0/1', "b'N.'"),
    ('loads 0/1', "'None'"),
    ('dumps 0/2', "b'\\x80\\x02N.'"),
    ('loads 0/2', "'None'"),
    ('dumps 0/3', "b'\\x80\\x03N.'"),
    ('loads 0/3', "'None'"),
    ('dumps 0/4', "b'\\x80\\x04N.'"),
    ('loads 0/4', "'None'"),
    ('dumps 0/5', "b'\\x80\\x05N.'"),
    ('loads 0/5', "'None'"),
    ('fix_imports 0', "b'\\x80\\x02N.'"),
    ('dumps 1/0', "b'I01\\n.'"),
    ('loads 1/0', "'True'"),
    ('dumps 1/1', "b'I01\\n.'"),
    ('loads 1/1', "'True'"),
    ('dumps 1/2', "b'\\x80\\x02\\x88.'"),
    ('loads 1/2', "'True'"),
    ('dumps 1/3', "b'\\x80\\x03\\x88.'"),
    ('loads 1/3', "'True'"),
    ('dumps 1/4', "b'\\x80\\x04\\x88.'"),
    ('loads 1/4', "'True'"),
    ('dumps 1/5', "b'\\x80\\x05\\x88.'"),
    ('loads 1/5', "'True'"),
    ('fix_imports 1', "b'\\x80\\x02\\x88.'"),
    ('dumps 2/0', "b'I00\\n.'"),
    ('loads 2/0', "'False'"),
    ('dumps 2/1', "b'I00\\n.'"),
    ('loads 2/1', "'False'"),
    ('dumps 2/2', "b'\\x80\\x02\\x89.'"),
    ('loads 2/2', "'False'"),
    ('dumps 2/3', "b'\\x80\\x03\\x89.'"),
    ('loads 2/3', "'False'"),
    ('dumps 2/4', "b'\\x80\\x04\\x89.'"),
    ('loads 2/4', "'False'"),
    ('dumps 2/5', "b'\\x80\\x05\\x89.'"),
    ('loads 2/5', "'False'"),
    ('fix_imports 2', "b'\\x80\\x02\\x89.'"),
    ('dumps 3/0', "b'I0\\n.'"),
    ('loads 3/0', "'0'"),
    ('dumps 3/1', "b'K\\x00.'"),
    ('loads 3/1', "'0'"),
    ('dumps 3/2', "b'\\x80\\x02K\\x00.'"),
    ('loads 3/2', "'0'"),
    ('dumps 3/3', "b'\\x80\\x03K\\x00.'"),
    ('loads 3/3', "'0'"),
    ('dumps 3/4', "b'\\x80\\x04K\\x00.'"),
    ('loads 3/4', "'0'"),
    ('dumps 3/5', "b'\\x80\\x05K\\x00.'"),
    ('loads 3/5', "'0'"),
    ('fix_imports 3', "b'\\x80\\x02K\\x00.'"),
    ('dumps 4/0', "b'I1\\n.'"),
    ('loads 4/0', "'1'"),
    ('dumps 4/1', "b'K\\x01.'"),
    ('loads 4/1', "'1'"),
    ('dumps 4/2', "b'\\x80\\x02K\\x01.'"),
    ('loads 4/2', "'1'"),
    ('dumps 4/3', "b'\\x80\\x03K\\x01.'"),
    ('loads 4/3', "'1'"),
    ('dumps 4/4', "b'\\x80\\x04K\\x01.'"),
    ('loads 4/4', "'1'"),
    ('dumps 4/5', "b'\\x80\\x05K\\x01.'"),
    ('loads 4/5', "'1'"),
    ('fix_imports 4', "b'\\x80\\x02K\\x01.'"),
    ('dumps 5/0', "b'I-1\\n.'"),
    ('loads 5/0', "'-1'"),
    ('dumps 5/1', "b'J\\xff\\xff\\xff\\xff.'"),
    ('loads 5/1', "'-1'"),
    ('dumps 5/2', "b'\\x80\\x02J\\xff\\xff\\xff\\xff.'"),
    ('loads 5/2', "'-1'"),
    ('dumps 5/3', "b'\\x80\\x03J\\xff\\xff\\xff\\xff.'"),
    ('loads 5/3', "'-1'"),
    ('dumps 5/4', "b'\\x80\\x04\\x95\\x06\\x00\\x00\\x00\\x00\\x00\\x00\\x00J\\xff\\xff\\xff\\xff.'"),
    ('loads 5/4', "'-1'"),
    ('dumps 5/5', "b'\\x80\\x05\\x95\\x06\\x00\\x00\\x00\\x00\\x00\\x00\\x00J\\xff\\xff\\xff\\xff.'"),
    ('loads 5/5', "'-1'"),
    ('fix_imports 5', "b'\\x80\\x02J\\xff\\xff\\xff\\xff.'"),
    ('dumps 6/0', "b'I255\\n.'"),
    ('loads 6/0', "'255'"),
    ('dumps 6/1', "b'K\\xff.'"),
    ('loads 6/1', "'255'"),
    ('dumps 6/2', "b'\\x80\\x02K\\xff.'"),
    ('loads 6/2', "'255'"),
    ('dumps 6/3', "b'\\x80\\x03K\\xff.'"),
    ('loads 6/3', "'255'"),
    ('dumps 6/4', "b'\\x80\\x04K\\xff.'"),
    ('loads 6/4', "'255'"),
    ('dumps 6/5', "b'\\x80\\x05K\\xff.'"),
    ('loads 6/5', "'255'"),
    ('fix_imports 6', "b'\\x80\\x02K\\xff.'"),
    ('dumps 7/0', "b'I256\\n.'"),
    ('loads 7/0', "'256'"),
    ('dumps 7/1', "b'M\\x00\\x01.'"),
    ('loads 7/1', "'256'"),
    ('dumps 7/2', "b'\\x80\\x02M\\x00\\x01.'"),
    ('loads 7/2', "'256'"),
    ('dumps 7/3', "b'\\x80\\x03M\\x00\\x01.'"),
    ('loads 7/3', "'256'"),
    ('dumps 7/4', "b'\\x80\\x04\\x95\\x04\\x00\\x00\\x00\\x00\\x00\\x00\\x00M\\x00\\x01.'"),
    ('loads 7/4', "'256'"),
    ('dumps 7/5', "b'\\x80\\x05\\x95\\x04\\x00\\x00\\x00\\x00\\x00\\x00\\x00M\\x00\\x01.'"),
    ('loads 7/5', "'256'"),
    ('fix_imports 7', "b'\\x80\\x02M\\x00\\x01.'"),
    ('dumps 8/0', "b'I65535\\n.'"),
    ('loads 8/0', "'65535'"),
    ('dumps 8/1', "b'M\\xff\\xff.'"),
    ('loads 8/1', "'65535'"),
    ('dumps 8/2', "b'\\x80\\x02M\\xff\\xff.'"),
    ('loads 8/2', "'65535'"),
    ('dumps 8/3', "b'\\x80\\x03M\\xff\\xff.'"),
    ('loads 8/3', "'65535'"),
    ('dumps 8/4', "b'\\x80\\x04\\x95\\x04\\x00\\x00\\x00\\x00\\x00\\x00\\x00M\\xff\\xff.'"),
    ('loads 8/4', "'65535'"),
    ('dumps 8/5', "b'\\x80\\x05\\x95\\x04\\x00\\x00\\x00\\x00\\x00\\x00\\x00M\\xff\\xff.'"),
    ('loads 8/5', "'65535'"),
    ('fix_imports 8', "b'\\x80\\x02M\\xff\\xff.'"),
    ('dumps 9/0', "b'I65536\\n.'"),
    ('loads 9/0', "'65536'"),
    ('dumps 9/1', "b'J\\x00\\x00\\x01\\x00.'"),
    ('loads 9/1', "'65536'"),
    ('dumps 9/2', "b'\\x80\\x02J\\x00\\x00\\x01\\x00.'"),
    ('loads 9/2', "'65536'"),
    ('dumps 9/3', "b'\\x80\\x03J\\x00\\x00\\x01\\x00.'"),
    ('loads 9/3', "'65536'"),
    ('dumps 9/4', "b'\\x80\\x04\\x95\\x06\\x00\\x00\\x00\\x00\\x00\\x00\\x00J\\x00\\x00\\x01\\x00.'"),
    ('loads 9/4', "'65536'"),
    ('dumps 9/5', "b'\\x80\\x05\\x95\\x06\\x00\\x00\\x00\\x00\\x00\\x00\\x00J\\x00\\x00\\x01\\x00.'"),
    ('loads 9/5', "'65536'"),
    ('fix_imports 9', "b'\\x80\\x02J\\x00\\x00\\x01\\x00.'"),
    ('dumps 10/0', "b'I2147483647\\n.'"),
    ('loads 10/0', "'2147483647'"),
    ('dumps 10/1', "b'J\\xff\\xff\\xff\\x7f.'"),
    ('loads 10/1', "'2147483647'"),
    ('dumps 10/2', "b'\\x80\\x02J\\xff\\xff\\xff\\x7f.'"),
    ('loads 10/2', "'2147483647'"),
    ('dumps 10/3', "b'\\x80\\x03J\\xff\\xff\\xff\\x7f.'"),
    ('loads 10/3', "'2147483647'"),
    ('dumps 10/4', "b'\\x80\\x04\\x95\\x06\\x00\\x00\\x00\\x00\\x00\\x00\\x00J\\xff\\xff\\xff\\x7f.'"),
    ('loads 10/4', "'2147483647'"),
    ('dumps 10/5', "b'\\x80\\x05\\x95\\x06\\x00\\x00\\x00\\x00\\x00\\x00\\x00J\\xff\\xff\\xff\\x7f.'"),
    ('loads 10/5', "'2147483647'"),
    ('fix_imports 10', "b'\\x80\\x02J\\xff\\xff\\xff\\x7f.'"),
    ('dumps 11/0', "b'I-2147483648\\n.'"),
    ('loads 11/0', "'-2147483648'"),
    ('dumps 11/1', "b'J\\x00\\x00\\x00\\x80.'"),
    ('loads 11/1', "'-2147483648'"),
    ('dumps 11/2', "b'\\x80\\x02J\\x00\\x00\\x00\\x80.'"),
    ('loads 11/2', "'-2147483648'"),
    ('dumps 11/3', "b'\\x80\\x03J\\x00\\x00\\x00\\x80.'"),
    ('loads 11/3', "'-2147483648'"),
    ('dumps 11/4', "b'\\x80\\x04\\x95\\x06\\x00\\x00\\x00\\x00\\x00\\x00\\x00J\\x00\\x00\\x00\\x80.'"),
    ('loads 11/4', "'-2147483648'"),
    ('dumps 11/5', "b'\\x80\\x05\\x95\\x06\\x00\\x00\\x00\\x00\\x00\\x00\\x00J\\x00\\x00\\x00\\x80.'"),
    ('loads 11/5', "'-2147483648'"),
    ('fix_imports 11', "b'\\x80\\x02J\\x00\\x00\\x00\\x80.'"),
    ('dumps 12/0', "b'L2147483648L\\n.'"),
    ('loads 12/0', "'2147483648'"),
    ('dumps 12/1', "b'L2147483648L\\n.'"),
    ('loads 12/1', "'2147483648'"),
    ('dumps 12/2', "b'\\x80\\x02\\x8a\\x05\\x00\\x00\\x00\\x80\\x00.'"),
    ('loads 12/2', "'2147483648'"),
    ('dumps 12/3', "b'\\x80\\x03\\x8a\\x05\\x00\\x00\\x00\\x80\\x00.'"),
    ('loads 12/3', "'2147483648'"),
    ('dumps 12/4', "b'\\x80\\x04\\x95\\x08\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8a\\x05\\x00\\x00\\x00\\x80\\x00.'"),
    ('loads 12/4', "'2147483648'"),
    ('dumps 12/5', "b'\\x80\\x05\\x95\\x08\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8a\\x05\\x00\\x00\\x00\\x80\\x00.'"),
    ('loads 12/5', "'2147483648'"),
    ('fix_imports 12', "b'\\x80\\x02\\x8a\\x05\\x00\\x00\\x00\\x80\\x00.'"),
    ('dumps 13/0', "b'L9223372036854775808L\\n.'"),
    ('loads 13/0', "'9223372036854775808'"),
    ('dumps 13/1', "b'L9223372036854775808L\\n.'"),
    ('loads 13/1', "'9223372036854775808'"),
    ('dumps 13/2', "b'\\x80\\x02\\x8a\\t\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x80\\x00.'"),
    ('loads 13/2', "'9223372036854775808'"),
    ('dumps 13/3', "b'\\x80\\x03\\x8a\\t\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x80\\x00.'"),
    ('loads 13/3', "'9223372036854775808'"),
    ('dumps 13/4', "b'\\x80\\x04\\x95\\x0c\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8a\\t\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x80\\x00.'"),
    ('loads 13/4', "'9223372036854775808'"),
    ('dumps 13/5', "b'\\x80\\x05\\x95\\x0c\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8a\\t\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x80\\x00.'"),
    ('loads 13/5', "'9223372036854775808'"),
    ('fix_imports 13', "b'\\x80\\x02\\x8a\\t\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x80\\x00.'"),
    ('dumps 14/0', "b'L-1267650600228229401496703205376L\\n.'"),
    ('loads 14/0', "'-1267650600228229401496703205376'"),
    ('dumps 14/1', "b'L-1267650600228229401496703205376L\\n.'"),
    ('loads 14/1', "'-1267650600228229401496703205376'"),
    ('dumps 14/2', "b'\\x80\\x02\\x8a\\r\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\xf0.'"),
    ('loads 14/2', "'-1267650600228229401496703205376'"),
    ('dumps 14/3', "b'\\x80\\x03\\x8a\\r\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\xf0.'"),
    ('loads 14/3', "'-1267650600228229401496703205376'"),
    ('dumps 14/4', "b'\\x80\\x04\\x95\\x10\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8a\\r\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\xf0.'"),
    ('loads 14/4', "'-1267650600228229401496703205376'"),
    ('dumps 14/5', "b'\\x80\\x05\\x95\\x10\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8a\\r\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\xf0.'"),
    ('loads 14/5', "'-1267650600228229401496703205376'"),
    ('fix_imports 14', "b'\\x80\\x02\\x8a\\r\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\xf0.'"),
    ('dumps 15/0', "b'L1000000000000000000000000000000L\\n.'"),
    ('loads 15/0', "'1000000000000000000000000000000'"),
    ('dumps 15/1', "b'L1000000000000000000000000000000L\\n.'"),
    ('loads 15/1', "'1000000000000000000000000000000'"),
    ('dumps 15/2', "b'\\x80\\x02\\x8a\\r\\x00\\x00\\x00@\\xea\\xedtF\\xd0\\x9c,\\x9f\\x0c.'"),
    ('loads 15/2', "'1000000000000000000000000000000'"),
    ('dumps 15/3', "b'\\x80\\x03\\x8a\\r\\x00\\x00\\x00@\\xea\\xedtF\\xd0\\x9c,\\x9f\\x0c.'"),
    ('loads 15/3', "'1000000000000000000000000000000'"),
    ('dumps 15/4', "b'\\x80\\x04\\x95\\x10\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8a\\r\\x00\\x00\\x00@\\xea\\xedtF\\xd0\\x9c,\\x9f\\x0c.'"),
    ('loads 15/4', "'1000000000000000000000000000000'"),
    ('dumps 15/5', "b'\\x80\\x05\\x95\\x10\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8a\\r\\x00\\x00\\x00@\\xea\\xedtF\\xd0\\x9c,\\x9f\\x0c.'"),
    ('loads 15/5', "'1000000000000000000000000000000'"),
    ('fix_imports 15', "b'\\x80\\x02\\x8a\\r\\x00\\x00\\x00@\\xea\\xedtF\\xd0\\x9c,\\x9f\\x0c.'"),
    ('dumps 16/0', "b'F0.0\\n.'"),
    ('loads 16/0', "'0.0'"),
    ('dumps 16/1', "b'G\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00.'"),
    ('loads 16/1', "'0.0'"),
    ('dumps 16/2', "b'\\x80\\x02G\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00.'"),
    ('loads 16/2', "'0.0'"),
    ('dumps 16/3', "b'\\x80\\x03G\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00.'"),
    ('loads 16/3', "'0.0'"),
    ('dumps 16/4', "b'\\x80\\x04\\x95\\n\\x00\\x00\\x00\\x00\\x00\\x00\\x00G\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00.'"),
    ('loads 16/4', "'0.0'"),
    ('dumps 16/5', "b'\\x80\\x05\\x95\\n\\x00\\x00\\x00\\x00\\x00\\x00\\x00G\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00.'"),
    ('loads 16/5', "'0.0'"),
    ('fix_imports 16', "b'\\x80\\x02G\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00.'"),
    ('dumps 17/0', "b'F-1.5\\n.'"),
    ('loads 17/0', "'-1.5'"),
    ('dumps 17/1', "b'G\\xbf\\xf8\\x00\\x00\\x00\\x00\\x00\\x00.'"),
    ('loads 17/1', "'-1.5'"),
    ('dumps 17/2', "b'\\x80\\x02G\\xbf\\xf8\\x00\\x00\\x00\\x00\\x00\\x00.'"),
    ('loads 17/2', "'-1.5'"),
    ('dumps 17/3', "b'\\x80\\x03G\\xbf\\xf8\\x00\\x00\\x00\\x00\\x00\\x00.'"),
    ('loads 17/3', "'-1.5'"),
    ('dumps 17/4', "b'\\x80\\x04\\x95\\n\\x00\\x00\\x00\\x00\\x00\\x00\\x00G\\xbf\\xf8\\x00\\x00\\x00\\x00\\x00\\x00.'"),
    ('loads 17/4', "'-1.5'"),
    ('dumps 17/5', "b'\\x80\\x05\\x95\\n\\x00\\x00\\x00\\x00\\x00\\x00\\x00G\\xbf\\xf8\\x00\\x00\\x00\\x00\\x00\\x00.'"),
    ('loads 17/5', "'-1.5'"),
    ('fix_imports 17', "b'\\x80\\x02G\\xbf\\xf8\\x00\\x00\\x00\\x00\\x00\\x00.'"),
    ('dumps 18/0', "b'F1e+300\\n.'"),
    ('loads 18/0', "'1e+300'"),
    ('dumps 18/1', "b'G~7\\xe4<\\x88\\x00u\\x9c.'"),
    ('loads 18/1', "'1e+300'"),
    ('dumps 18/2', "b'\\x80\\x02G~7\\xe4<\\x88\\x00u\\x9c.'"),
    ('loads 18/2', "'1e+300'"),
    ('dumps 18/3', "b'\\x80\\x03G~7\\xe4<\\x88\\x00u\\x9c.'"),
    ('loads 18/3', "'1e+300'"),
    ('dumps 18/4', "b'\\x80\\x04\\x95\\n\\x00\\x00\\x00\\x00\\x00\\x00\\x00G~7\\xe4<\\x88\\x00u\\x9c.'"),
    ('loads 18/4', "'1e+300'"),
    ('dumps 18/5', "b'\\x80\\x05\\x95\\n\\x00\\x00\\x00\\x00\\x00\\x00\\x00G~7\\xe4<\\x88\\x00u\\x9c.'"),
    ('loads 18/5', "'1e+300'"),
    ('fix_imports 18', "b'\\x80\\x02G~7\\xe4<\\x88\\x00u\\x9c.'"),
    ('dumps 19/0', "b'Finf\\n.'"),
    ('loads 19/0', "'inf'"),
    ('dumps 19/1', "b'G\\x7f\\xf0\\x00\\x00\\x00\\x00\\x00\\x00.'"),
    ('loads 19/1', "'inf'"),
    ('dumps 19/2', "b'\\x80\\x02G\\x7f\\xf0\\x00\\x00\\x00\\x00\\x00\\x00.'"),
    ('loads 19/2', "'inf'"),
    ('dumps 19/3', "b'\\x80\\x03G\\x7f\\xf0\\x00\\x00\\x00\\x00\\x00\\x00.'"),
    ('loads 19/3', "'inf'"),
    ('dumps 19/4', "b'\\x80\\x04\\x95\\n\\x00\\x00\\x00\\x00\\x00\\x00\\x00G\\x7f\\xf0\\x00\\x00\\x00\\x00\\x00\\x00.'"),
    ('loads 19/4', "'inf'"),
    ('dumps 19/5', "b'\\x80\\x05\\x95\\n\\x00\\x00\\x00\\x00\\x00\\x00\\x00G\\x7f\\xf0\\x00\\x00\\x00\\x00\\x00\\x00.'"),
    ('loads 19/5', "'inf'"),
    ('fix_imports 19', "b'\\x80\\x02G\\x7f\\xf0\\x00\\x00\\x00\\x00\\x00\\x00.'"),
    ('dumps 20/0', "b'F0.3333333333333333\\n.'"),
    ('loads 20/0', "'0.3333333333333333'"),
    ('dumps 20/1', "b'G?\\xd5UUUUUU.'"),
    ('loads 20/1', "'0.3333333333333333'"),
    ('dumps 20/2', "b'\\x80\\x02G?\\xd5UUUUUU.'"),
    ('loads 20/2', "'0.3333333333333333'"),
    ('dumps 20/3', "b'\\x80\\x03G?\\xd5UUUUUU.'"),
    ('loads 20/3', "'0.3333333333333333'"),
    ('dumps 20/4', "b'\\x80\\x04\\x95\\n\\x00\\x00\\x00\\x00\\x00\\x00\\x00G?\\xd5UUUUUU.'"),
    ('loads 20/4', "'0.3333333333333333'"),
    ('dumps 20/5', "b'\\x80\\x05\\x95\\n\\x00\\x00\\x00\\x00\\x00\\x00\\x00G?\\xd5UUUUUU.'"),
    ('loads 20/5', "'0.3333333333333333'"),
    ('fix_imports 20', "b'\\x80\\x02G?\\xd5UUUUUU.'"),
    ('dumps 21/0', "b'V\\np0\\n.'"),
    ('loads 21/0', '"\'\'"'),
    ('dumps 21/1', "b'X\\x00\\x00\\x00\\x00q\\x00.'"),
    ('loads 21/1', '"\'\'"'),
    ('dumps 21/2', "b'\\x80\\x02X\\x00\\x00\\x00\\x00q\\x00.'"),
    ('loads 21/2', '"\'\'"'),
    ('dumps 21/3', "b'\\x80\\x03X\\x00\\x00\\x00\\x00q\\x00.'"),
    ('loads 21/3', '"\'\'"'),
    ('dumps 21/4', "b'\\x80\\x04\\x95\\x04\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x00\\x94.'"),
    ('loads 21/4', '"\'\'"'),
    ('dumps 21/5', "b'\\x80\\x05\\x95\\x04\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x00\\x94.'"),
    ('loads 21/5', '"\'\'"'),
    ('fix_imports 21', "b'\\x80\\x02X\\x00\\x00\\x00\\x00q\\x00.'"),
    ('dumps 22/0', "b'Vabc\\np0\\n.'"),
    ('loads 22/0', '"\'abc\'"'),
    ('dumps 22/1', "b'X\\x03\\x00\\x00\\x00abcq\\x00.'"),
    ('loads 22/1', '"\'abc\'"'),
    ('dumps 22/2', "b'\\x80\\x02X\\x03\\x00\\x00\\x00abcq\\x00.'"),
    ('loads 22/2', '"\'abc\'"'),
    ('dumps 22/3', "b'\\x80\\x03X\\x03\\x00\\x00\\x00abcq\\x00.'"),
    ('loads 22/3', '"\'abc\'"'),
    ('dumps 22/4', "b'\\x80\\x04\\x95\\x07\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x03abc\\x94.'"),
    ('loads 22/4', '"\'abc\'"'),
    ('dumps 22/5', "b'\\x80\\x05\\x95\\x07\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x03abc\\x94.'"),
    ('loads 22/5', '"\'abc\'"'),
    ('fix_imports 22', "b'\\x80\\x02X\\x03\\x00\\x00\\x00abcq\\x00.'"),
    ('dumps 23/0', "b'V\\xe9t\\xe9\\np0\\n.'"),
    ('loads 23/0', '"\'été\'"'),
    ('dumps 23/1', "b'X\\x05\\x00\\x00\\x00\\xc3\\xa9t\\xc3\\xa9q\\x00.'"),
    ('loads 23/1', '"\'été\'"'),
    ('dumps 23/2', "b'\\x80\\x02X\\x05\\x00\\x00\\x00\\xc3\\xa9t\\xc3\\xa9q\\x00.'"),
    ('loads 23/2', '"\'été\'"'),
    ('dumps 23/3', "b'\\x80\\x03X\\x05\\x00\\x00\\x00\\xc3\\xa9t\\xc3\\xa9q\\x00.'"),
    ('loads 23/3', '"\'été\'"'),
    ('dumps 23/4', "b'\\x80\\x04\\x95\\t\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05\\xc3\\xa9t\\xc3\\xa9\\x94.'"),
    ('loads 23/4', '"\'été\'"'),
    ('dumps 23/5', "b'\\x80\\x05\\x95\\t\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05\\xc3\\xa9t\\xc3\\xa9\\x94.'"),
    ('loads 23/5', '"\'été\'"'),
    ('fix_imports 23', "b'\\x80\\x02X\\x05\\x00\\x00\\x00\\xc3\\xa9t\\xc3\\xa9q\\x00.'"),
    ('dumps 24/0', "b'V\\\\u20ac\\np0\\n.'"),
    ('loads 24/0', '"\'€\'"'),
    ('dumps 24/1', "b'X\\x03\\x00\\x00\\x00\\xe2\\x82\\xacq\\x00.'"),
    ('loads 24/1', '"\'€\'"'),
    ('dumps 24/2', "b'\\x80\\x02X\\x03\\x00\\x00\\x00\\xe2\\x82\\xacq\\x00.'"),
    ('loads 24/2', '"\'€\'"'),
    ('dumps 24/3', "b'\\x80\\x03X\\x03\\x00\\x00\\x00\\xe2\\x82\\xacq\\x00.'"),
    ('loads 24/3', '"\'€\'"'),
    ('dumps 24/4', "b'\\x80\\x04\\x95\\x07\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x03\\xe2\\x82\\xac\\x94.'"),
    ('loads 24/4', '"\'€\'"'),
    ('dumps 24/5', "b'\\x80\\x05\\x95\\x07\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x03\\xe2\\x82\\xac\\x94.'"),
    ('loads 24/5', '"\'€\'"'),
    ('fix_imports 24', "b'\\x80\\x02X\\x03\\x00\\x00\\x00\\xe2\\x82\\xacq\\x00.'"),
    ('dumps 25/0', "b'Va\\\\u000ab\\\\u005cc\\np0\\n.'"),
    ('loads 25/0', '"\'a\\\\nb\\\\\\\\c\'"'),
    ('dumps 25/1', "b'X\\x05\\x00\\x00\\x00a\\nb\\\\cq\\x00.'"),
    ('loads 25/1', '"\'a\\\\nb\\\\\\\\c\'"'),
    ('dumps 25/2', "b'\\x80\\x02X\\x05\\x00\\x00\\x00a\\nb\\\\cq\\x00.'"),
    ('loads 25/2', '"\'a\\\\nb\\\\\\\\c\'"'),
    ('dumps 25/3', "b'\\x80\\x03X\\x05\\x00\\x00\\x00a\\nb\\\\cq\\x00.'"),
    ('loads 25/3', '"\'a\\\\nb\\\\\\\\c\'"'),
    ('dumps 25/4', "b'\\x80\\x04\\x95\\t\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05a\\nb\\\\c\\x94.'"),
    ('loads 25/4', '"\'a\\\\nb\\\\\\\\c\'"'),
    ('dumps 25/5', "b'\\x80\\x05\\x95\\t\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05a\\nb\\\\c\\x94.'"),
    ('loads 25/5', '"\'a\\\\nb\\\\\\\\c\'"'),
    ('fix_imports 25', "b'\\x80\\x02X\\x05\\x00\\x00\\x00a\\nb\\\\cq\\x00.'"),
    ('dumps 26/0', "b'V\\\\ud800x\\np0\\n.'"),
    ('loads 26/0', '"\'\\\\ud800x\'"'),
    ('dumps 26/1', "b'X\\x04\\x00\\x00\\x00\\xed\\xa0\\x80xq\\x00.'"),
    ('loads 26/1', '"\'\\\\ud800x\'"'),
    ('dumps 26/2', "b'\\x80\\x02X\\x04\\x00\\x00\\x00\\xed\\xa0\\x80xq\\x00.'"),
    ('loads 26/2', '"\'\\\\ud800x\'"'),
    ('dumps 26/3', "b'\\x80\\x03X\\x04\\x00\\x00\\x00\\xed\\xa0\\x80xq\\x00.'"),
    ('loads 26/3', '"\'\\\\ud800x\'"'),
    ('dumps 26/4', "b'\\x80\\x04\\x95\\x08\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x04\\xed\\xa0\\x80x\\x94.'"),
    ('loads 26/4', '"\'\\\\ud800x\'"'),
    ('dumps 26/5', "b'\\x80\\x05\\x95\\x08\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x04\\xed\\xa0\\x80x\\x94.'"),
    ('loads 26/5', '"\'\\\\ud800x\'"'),
    ('fix_imports 26', "b'\\x80\\x02X\\x04\\x00\\x00\\x00\\xed\\xa0\\x80xq\\x00.'"),
    ('dumps 27/0', 'sha1:3e48fef738e23fdfeaac54af7908d42dff10d017'),
    ('loads 27/0', '"\'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"'),
    ('dumps 27/1', 'sha1:c9a69330843babc7caf744b66adbcecff80a44d4'),
    ('loads 27/1', '"\'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"'),
    ('dumps 27/2', 'sha1:146ab3d4f9abc5f42422bc6b546efcfda12eb850'),
    ('loads 27/2', '"\'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"'),
    ('dumps 27/3', 'sha1:46489a3687c1aea60e11b44b377dd67640559254'),
    ('loads 27/3', '"\'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"'),
    ('dumps 27/4', 'sha1:df2ea49b03b7d601220f4d790977b92c86917a2f'),
    ('loads 27/4', '"\'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"'),
    ('dumps 27/5', 'sha1:64ab0c665fe2a78096bb94226377b15ffec327b0'),
    ('loads 27/5', '"\'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"'),
    ('fix_imports 27', 'sha1:146ab3d4f9abc5f42422bc6b546efcfda12eb850'),
    ('dumps 28/0', "b'c__builtin__\\nbytes\\np0\\n(tRp1\\n.'"),
    ('loads 28/0', '"b\'\'"'),
    ('dumps 28/1', "b'c__builtin__\\nbytes\\nq\\x00)Rq\\x01.'"),
    ('loads 28/1', '"b\'\'"'),
    ('dumps 28/2', "b'\\x80\\x02c__builtin__\\nbytes\\nq\\x00)Rq\\x01.'"),
    ('loads 28/2', '"b\'\'"'),
    ('dumps 28/3', "b'\\x80\\x03C\\x00q\\x00.'"),
    ('loads 28/3', '"b\'\'"'),
    ('dumps 28/4', "b'\\x80\\x04\\x95\\x04\\x00\\x00\\x00\\x00\\x00\\x00\\x00C\\x00\\x94.'"),
    ('loads 28/4', '"b\'\'"'),
    ('dumps 28/5', "b'\\x80\\x05\\x95\\x04\\x00\\x00\\x00\\x00\\x00\\x00\\x00C\\x00\\x94.'"),
    ('loads 28/5', '"b\'\'"'),
    ('fix_imports 28', "b'\\x80\\x02cbuiltins\\nbytes\\nq\\x00)Rq\\x01.'"),
    ('dumps 29/0', "b'c_codecs\\nencode\\np0\\n(Vabc\\np1\\nVlatin1\\np2\\ntp3\\nRp4\\n.'"),
    ('loads 29/0', '"b\'abc\'"'),
    ('dumps 29/1', "b'c_codecs\\nencode\\nq\\x00(X\\x03\\x00\\x00\\x00abcq\\x01X\\x06\\x00\\x00\\x00latin1q\\x02tq\\x03Rq\\x04.'"),
    ('loads 29/1', '"b\'abc\'"'),
    ('dumps 29/2', "b'\\x80\\x02c_codecs\\nencode\\nq\\x00X\\x03\\x00\\x00\\x00abcq\\x01X\\x06\\x00\\x00\\x00latin1q\\x02\\x86q\\x03Rq\\x04.'"),
    ('loads 29/2', '"b\'abc\'"'),
    ('dumps 29/3', "b'\\x80\\x03C\\x03abcq\\x00.'"),
    ('loads 29/3', '"b\'abc\'"'),
    ('dumps 29/4', "b'\\x80\\x04\\x95\\x07\\x00\\x00\\x00\\x00\\x00\\x00\\x00C\\x03abc\\x94.'"),
    ('loads 29/4', '"b\'abc\'"'),
    ('dumps 29/5', "b'\\x80\\x05\\x95\\x07\\x00\\x00\\x00\\x00\\x00\\x00\\x00C\\x03abc\\x94.'"),
    ('loads 29/5', '"b\'abc\'"'),
    ('fix_imports 29', "b'\\x80\\x02c_codecs\\nencode\\nq\\x00X\\x03\\x00\\x00\\x00abcq\\x01X\\x06\\x00\\x00\\x00latin1q\\x02\\x86q\\x03Rq\\x04.'"),
    ('dumps 30/0', 'sha1:18255518ee6586a34286853339f75c1c4d605336'),
    ('loads 30/0', '"b\'\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\x"'),
    ('dumps 30/1', 'sha1:9a8678a1b71afa70b701f4b3dfc76b8070a7895f'),
    ('loads 30/1', '"b\'\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\x"'),
    ('dumps 30/2', 'sha1:04e5338ba88f43eff283701ce3c756449033f1ca'),
    ('loads 30/2', '"b\'\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\x"'),
    ('dumps 30/3', 'sha1:6b73245c0f445140a7b83666a60e25d8ebde8142'),
    ('loads 30/3', '"b\'\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\x"'),
    ('dumps 30/4', 'sha1:8a30900c7117223aea47e236ad40466656fe6ddf'),
    ('loads 30/4', '"b\'\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\x"'),
    ('dumps 30/5', 'sha1:4fcb9d57776494d9016456dd24e92ef29bec1d7f'),
    ('loads 30/5', '"b\'\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\xff\\\\x00\\\\x"'),
    ('fix_imports 30', 'sha1:04e5338ba88f43eff283701ce3c756449033f1ca'),
    ('dumps 31/0', "b'c__builtin__\\nbytearray\\np0\\n(c_codecs\\nencode\\np1\\n(Vba\\np2\\nVlatin1\\np3\\ntp4\\nRp5\\ntp6\\nRp7\\n.'"),
    ('loads 31/0', '"bytearray(b\'ba\')"'),
    ('dumps 31/1', "b'c__builtin__\\nbytearray\\nq\\x00(c_codecs\\nencode\\nq\\x01(X\\x02\\x00\\x00\\x00baq\\x02X\\x06\\x00\\x00\\x00latin1q\\x03tq\\x04Rq\\x05tq\\x06Rq\\x07.'"),
    ('loads 31/1', '"bytearray(b\'ba\')"'),
    ('dumps 31/2', "b'\\x80\\x02c__builtin__\\nbytearray\\nq\\x00c_codecs\\nencode\\nq\\x01X\\x02\\x00\\x00\\x00baq\\x02X\\x06\\x00\\x00\\x00latin1q\\x03\\x86q\\x04Rq\\x05\\x85q\\x06Rq\\x07.'"),
    ('loads 31/2', '"bytearray(b\'ba\')"'),
    ('dumps 31/3', "b'\\x80\\x03cbuiltins\\nbytearray\\nq\\x00C\\x02baq\\x01\\x85q\\x02Rq\\x03.'"),
    ('loads 31/3', '"bytearray(b\'ba\')"'),
    ('dumps 31/4', "b'\\x80\\x04\\x95#\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x08builtins\\x94\\x8c\\tbytearray\\x94\\x93\\x94C\\x02ba\\x94\\x85\\x94R\\x94.'"),
    ('loads 31/4', '"bytearray(b\'ba\')"'),
    ('dumps 31/5', "b'\\x80\\x05\\x95\\r\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x96\\x02\\x00\\x00\\x00\\x00\\x00\\x00\\x00ba\\x94.'"),
    ('loads 31/5', '"bytearray(b\'ba\')"'),
    ('fix_imports 31', "b'\\x80\\x02cbuiltins\\nbytearray\\nq\\x00c_codecs\\nencode\\nq\\x01X\\x02\\x00\\x00\\x00baq\\x02X\\x06\\x00\\x00\\x00latin1q\\x03\\x86q\\x04Rq\\x05\\x85q\\x06Rq\\x07.'"),
    ('dumps 32/0', "b'c__builtin__\\nbytearray\\np0\\n(tRp1\\n.'"),
    ('loads 32/0', '"bytearray(b\'\')"'),
    ('dumps 32/1', "b'c__builtin__\\nbytearray\\nq\\x00)Rq\\x01.'"),
    ('loads 32/1', '"bytearray(b\'\')"'),
    ('dumps 32/2', "b'\\x80\\x02c__builtin__\\nbytearray\\nq\\x00)Rq\\x01.'"),
    ('loads 32/2', '"bytearray(b\'\')"'),
    ('dumps 32/3', "b'\\x80\\x03cbuiltins\\nbytearray\\nq\\x00)Rq\\x01.'"),
    ('loads 32/3', '"bytearray(b\'\')"'),
    ('dumps 32/4', "b'\\x80\\x04\\x95\\x1d\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x08builtins\\x94\\x8c\\tbytearray\\x94\\x93\\x94)R\\x94.'"),
    ('loads 32/4', '"bytearray(b\'\')"'),
    ('dumps 32/5', "b'\\x80\\x05\\x95\\x0b\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x96\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x94.'"),
    ('loads 32/5', '"bytearray(b\'\')"'),
    ('fix_imports 32', "b'\\x80\\x02cbuiltins\\nbytearray\\nq\\x00)Rq\\x01.'"),
    ('dumps 33/0', "b'(t.'"),
    ('loads 33/0', "'()'"),
    ('dumps 33/1', "b').'"),
    ('loads 33/1', "'()'"),
    ('dumps 33/2', "b'\\x80\\x02).'"),
    ('loads 33/2', "'()'"),
    ('dumps 33/3', "b'\\x80\\x03).'"),
    ('loads 33/3', "'()'"),
    ('dumps 33/4', "b'\\x80\\x04).'"),
    ('loads 33/4', "'()'"),
    ('dumps 33/5', "b'\\x80\\x05).'"),
    ('loads 33/5', "'()'"),
    ('fix_imports 33', "b'\\x80\\x02).'"),
    ('dumps 34/0', "b'(I1\\ntp0\\n.'"),
    ('loads 34/0', "'(1,)'"),
    ('dumps 34/1', "b'(K\\x01tq\\x00.'"),
    ('loads 34/1', "'(1,)'"),
    ('dumps 34/2', "b'\\x80\\x02K\\x01\\x85q\\x00.'"),
    ('loads 34/2', "'(1,)'"),
    ('dumps 34/3', "b'\\x80\\x03K\\x01\\x85q\\x00.'"),
    ('loads 34/3', "'(1,)'"),
    ('dumps 34/4', "b'\\x80\\x04\\x95\\x05\\x00\\x00\\x00\\x00\\x00\\x00\\x00K\\x01\\x85\\x94.'"),
    ('loads 34/4', "'(1,)'"),
    ('dumps 34/5', "b'\\x80\\x05\\x95\\x05\\x00\\x00\\x00\\x00\\x00\\x00\\x00K\\x01\\x85\\x94.'"),
    ('loads 34/5', "'(1,)'"),
    ('fix_imports 34', "b'\\x80\\x02K\\x01\\x85q\\x00.'"),
    ('dumps 35/0', "b'(I1\\nI2\\ntp0\\n.'"),
    ('loads 35/0', "'(1, 2)'"),
    ('dumps 35/1', "b'(K\\x01K\\x02tq\\x00.'"),
    ('loads 35/1', "'(1, 2)'"),
    ('dumps 35/2', "b'\\x80\\x02K\\x01K\\x02\\x86q\\x00.'"),
    ('loads 35/2', "'(1, 2)'"),
    ('dumps 35/3', "b'\\x80\\x03K\\x01K\\x02\\x86q\\x00.'"),
    ('loads 35/3', "'(1, 2)'"),
    ('dumps 35/4', "b'\\x80\\x04\\x95\\x07\\x00\\x00\\x00\\x00\\x00\\x00\\x00K\\x01K\\x02\\x86\\x94.'"),
    ('loads 35/4', "'(1, 2)'"),
    ('dumps 35/5', "b'\\x80\\x05\\x95\\x07\\x00\\x00\\x00\\x00\\x00\\x00\\x00K\\x01K\\x02\\x86\\x94.'"),
    ('loads 35/5', "'(1, 2)'"),
    ('fix_imports 35', "b'\\x80\\x02K\\x01K\\x02\\x86q\\x00.'"),
    ('dumps 36/0', "b'(I1\\nI2\\nI3\\ntp0\\n.'"),
    ('loads 36/0', "'(1, 2, 3)'"),
    ('dumps 36/1', "b'(K\\x01K\\x02K\\x03tq\\x00.'"),
    ('loads 36/1', "'(1, 2, 3)'"),
    ('dumps 36/2', "b'\\x80\\x02K\\x01K\\x02K\\x03\\x87q\\x00.'"),
    ('loads 36/2', "'(1, 2, 3)'"),
    ('dumps 36/3', "b'\\x80\\x03K\\x01K\\x02K\\x03\\x87q\\x00.'"),
    ('loads 36/3', "'(1, 2, 3)'"),
    ('dumps 36/4', "b'\\x80\\x04\\x95\\t\\x00\\x00\\x00\\x00\\x00\\x00\\x00K\\x01K\\x02K\\x03\\x87\\x94.'"),
    ('loads 36/4', "'(1, 2, 3)'"),
    ('dumps 36/5', "b'\\x80\\x05\\x95\\t\\x00\\x00\\x00\\x00\\x00\\x00\\x00K\\x01K\\x02K\\x03\\x87\\x94.'"),
    ('loads 36/5', "'(1, 2, 3)'"),
    ('fix_imports 36', "b'\\x80\\x02K\\x01K\\x02K\\x03\\x87q\\x00.'"),
    ('dumps 37/0', "b'(I1\\nI2\\nI3\\nI4\\ntp0\\n.'"),
    ('loads 37/0', "'(1, 2, 3, 4)'"),
    ('dumps 37/1', "b'(K\\x01K\\x02K\\x03K\\x04tq\\x00.'"),
    ('loads 37/1', "'(1, 2, 3, 4)'"),
    ('dumps 37/2', "b'\\x80\\x02(K\\x01K\\x02K\\x03K\\x04tq\\x00.'"),
    ('loads 37/2', "'(1, 2, 3, 4)'"),
    ('dumps 37/3', "b'\\x80\\x03(K\\x01K\\x02K\\x03K\\x04tq\\x00.'"),
    ('loads 37/3', "'(1, 2, 3, 4)'"),
    ('dumps 37/4', "b'\\x80\\x04\\x95\\x0c\\x00\\x00\\x00\\x00\\x00\\x00\\x00(K\\x01K\\x02K\\x03K\\x04t\\x94.'"),
    ('loads 37/4', "'(1, 2, 3, 4)'"),
    ('dumps 37/5', "b'\\x80\\x05\\x95\\x0c\\x00\\x00\\x00\\x00\\x00\\x00\\x00(K\\x01K\\x02K\\x03K\\x04t\\x94.'"),
    ('loads 37/5', "'(1, 2, 3, 4)'"),
    ('fix_imports 37', "b'\\x80\\x02(K\\x01K\\x02K\\x03K\\x04tq\\x00.'"),
    ('dumps 38/0', "b'(lp0\\n.'"),
    ('loads 38/0', "'[]'"),
    ('dumps 38/1', "b']q\\x00.'"),
    ('loads 38/1', "'[]'"),
    ('dumps 38/2', "b'\\x80\\x02]q\\x00.'"),
    ('loads 38/2', "'[]'"),
    ('dumps 38/3', "b'\\x80\\x03]q\\x00.'"),
    ('loads 38/3', "'[]'"),
    ('dumps 38/4', "b'\\x80\\x04]\\x94.'"),
    ('loads 38/4', "'[]'"),
    ('dumps 38/5', "b'\\x80\\x05]\\x94.'"),
    ('loads 38/5', "'[]'"),
    ('fix_imports 38', "b'\\x80\\x02]q\\x00.'"),
    ('dumps 39/0', "b'(lp0\\nI1\\naVa\\np1\\naNa.'"),
    ('loads 39/0', '"[1, \'a\', None]"'),
    ('dumps 39/1', "b']q\\x00(K\\x01X\\x01\\x00\\x00\\x00aq\\x01Ne.'"),
    ('loads 39/1', '"[1, \'a\', None]"'),
    ('dumps 39/2', "b'\\x80\\x02]q\\x00(K\\x01X\\x01\\x00\\x00\\x00aq\\x01Ne.'"),
    ('loads 39/2', '"[1, \'a\', None]"'),
    ('dumps 39/3', "b'\\x80\\x03]q\\x00(K\\x01X\\x01\\x00\\x00\\x00aq\\x01Ne.'"),
    ('loads 39/3', '"[1, \'a\', None]"'),
    ('dumps 39/4', "b'\\x80\\x04\\x95\\x0c\\x00\\x00\\x00\\x00\\x00\\x00\\x00]\\x94(K\\x01\\x8c\\x01a\\x94Ne.'"),
    ('loads 39/4', '"[1, \'a\', None]"'),
    ('dumps 39/5', "b'\\x80\\x05\\x95\\x0c\\x00\\x00\\x00\\x00\\x00\\x00\\x00]\\x94(K\\x01\\x8c\\x01a\\x94Ne.'"),
    ('loads 39/5', '"[1, \'a\', None]"'),
    ('fix_imports 39', "b'\\x80\\x02]q\\x00(K\\x01X\\x01\\x00\\x00\\x00aq\\x01Ne.'"),
    ('dumps 40/0', "b'(dp0\\n.'"),
    ('loads 40/0', "'{}'"),
    ('dumps 40/1', "b'}q\\x00.'"),
    ('loads 40/1', "'{}'"),
    ('dumps 40/2', "b'\\x80\\x02}q\\x00.'"),
    ('loads 40/2', "'{}'"),
    ('dumps 40/3', "b'\\x80\\x03}q\\x00.'"),
    ('loads 40/3', "'{}'"),
    ('dumps 40/4', "b'\\x80\\x04}\\x94.'"),
    ('loads 40/4', "'{}'"),
    ('dumps 40/5', "b'\\x80\\x05}\\x94.'"),
    ('loads 40/5', "'{}'"),
    ('fix_imports 40', "b'\\x80\\x02}q\\x00.'"),
    ('dumps 41/0', "b'(dp0\\nVa\\np1\\nI1\\nsI2\\n(lp2\\nI3\\nas.'"),
    ('loads 41/0', '"{\'a\': 1, 2: [3]}"'),
    ('dumps 41/1', "b'}q\\x00(X\\x01\\x00\\x00\\x00aq\\x01K\\x01K\\x02]q\\x02K\\x03au.'"),
    ('loads 41/1', '"{\'a\': 1, 2: [3]}"'),
    ('dumps 41/2', "b'\\x80\\x02}q\\x00(X\\x01\\x00\\x00\\x00aq\\x01K\\x01K\\x02]q\\x02K\\x03au.'"),
    ('loads 41/2', '"{\'a\': 1, 2: [3]}"'),
    ('dumps 41/3', "b'\\x80\\x03}q\\x00(X\\x01\\x00\\x00\\x00aq\\x01K\\x01K\\x02]q\\x02K\\x03au.'"),
    ('loads 41/3', '"{\'a\': 1, 2: [3]}"'),
    ('dumps 41/4', "b'\\x80\\x04\\x95\\x12\\x00\\x00\\x00\\x00\\x00\\x00\\x00}\\x94(\\x8c\\x01a\\x94K\\x01K\\x02]\\x94K\\x03au.'"),
    ('loads 41/4', '"{\'a\': 1, 2: [3]}"'),
    ('dumps 41/5', "b'\\x80\\x05\\x95\\x12\\x00\\x00\\x00\\x00\\x00\\x00\\x00}\\x94(\\x8c\\x01a\\x94K\\x01K\\x02]\\x94K\\x03au.'"),
    ('loads 41/5', '"{\'a\': 1, 2: [3]}"'),
    ('fix_imports 41', "b'\\x80\\x02}q\\x00(X\\x01\\x00\\x00\\x00aq\\x01K\\x01K\\x02]q\\x02K\\x03au.'"),
    ('dumps 42/0', "b'c__builtin__\\nset\\np0\\n((lp1\\ntp2\\nRp3\\n.'"),
    ('loads 42/0', "'set()'"),
    ('dumps 42/1', "b'c__builtin__\\nset\\nq\\x00(]q\\x01tq\\x02Rq\\x03.'"),
    ('loads 42/1', "'set()'"),
    ('dumps 42/2', "b'\\x80\\x02c__builtin__\\nset\\nq\\x00]q\\x01\\x85q\\x02Rq\\x03.'"),
    ('loads 42/2', "'set()'"),
    ('dumps 42/3', "b'\\x80\\x03cbuiltins\\nset\\nq\\x00]q\\x01\\x85q\\x02Rq\\x03.'"),
    ('loads 42/3', "'set()'"),
    ('dumps 42/4', "b'\\x80\\x04\\x8f\\x94.'"),
    ('loads 42/4', "'set()'"),
    ('dumps 42/5', "b'\\x80\\x05\\x8f\\x94.'"),
    ('loads 42/5', "'set()'"),
    ('fix_imports 42', "b'\\x80\\x02cbuiltins\\nset\\nq\\x00]q\\x01\\x85q\\x02Rq\\x03.'"),
    ('dumps 43/0', "b'c__builtin__\\nset\\np0\\n((lp1\\nI1\\naI2\\naI3\\natp2\\nRp3\\n.'"),
    ('loads 43/0', "'{1, 2, 3}'"),
    ('dumps 43/1', "b'c__builtin__\\nset\\nq\\x00(]q\\x01(K\\x01K\\x02K\\x03etq\\x02Rq\\x03.'"),
    ('loads 43/1', "'{1, 2, 3}'"),
    ('dumps 43/2', "b'\\x80\\x02c__builtin__\\nset\\nq\\x00]q\\x01(K\\x01K\\x02K\\x03e\\x85q\\x02Rq\\x03.'"),
    ('loads 43/2', "'{1, 2, 3}'"),
    ('dumps 43/3', "b'\\x80\\x03cbuiltins\\nset\\nq\\x00]q\\x01(K\\x01K\\x02K\\x03e\\x85q\\x02Rq\\x03.'"),
    ('loads 43/3', "'{1, 2, 3}'"),
    ('dumps 43/4', "b'\\x80\\x04\\x95\\x0b\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8f\\x94(K\\x01K\\x02K\\x03\\x90.'"),
    ('loads 43/4', "'{1, 2, 3}'"),
    ('dumps 43/5', "b'\\x80\\x05\\x95\\x0b\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8f\\x94(K\\x01K\\x02K\\x03\\x90.'"),
    ('loads 43/5', "'{1, 2, 3}'"),
    ('fix_imports 43', "b'\\x80\\x02cbuiltins\\nset\\nq\\x00]q\\x01(K\\x01K\\x02K\\x03e\\x85q\\x02Rq\\x03.'"),
    ('dumps 44/0', "b'c__builtin__\\nfrozenset\\np0\\n((lp1\\ntp2\\nRp3\\n.'"),
    ('loads 44/0', "'frozenset()'"),
    ('dumps 44/1', "b'c__builtin__\\nfrozenset\\nq\\x00(]q\\x01tq\\x02Rq\\x03.'"),
    ('loads 44/1', "'frozenset()'"),
    ('dumps 44/2', "b'\\x80\\x02c__builtin__\\nfrozenset\\nq\\x00]q\\x01\\x85q\\x02Rq\\x03.'"),
    ('loads 44/2', "'frozenset()'"),
    ('dumps 44/3', "b'\\x80\\x03cbuiltins\\nfrozenset\\nq\\x00]q\\x01\\x85q\\x02Rq\\x03.'"),
    ('loads 44/3', "'frozenset()'"),
    ('dumps 44/4', "b'\\x80\\x04\\x95\\x04\\x00\\x00\\x00\\x00\\x00\\x00\\x00(\\x91\\x94.'"),
    ('loads 44/4', "'frozenset()'"),
    ('dumps 44/5', "b'\\x80\\x05\\x95\\x04\\x00\\x00\\x00\\x00\\x00\\x00\\x00(\\x91\\x94.'"),
    ('loads 44/5', "'frozenset()'"),
    ('fix_imports 44', "b'\\x80\\x02cbuiltins\\nfrozenset\\nq\\x00]q\\x01\\x85q\\x02Rq\\x03.'"),
    ('dumps 45/0', "b'c__builtin__\\nfrozenset\\np0\\n((lp1\\nVq\\np2\\natp3\\nRp4\\n.'"),
    ('loads 45/0', '"frozenset({\'q\'})"'),
    ('dumps 45/1', "b'c__builtin__\\nfrozenset\\nq\\x00(]q\\x01X\\x01\\x00\\x00\\x00qq\\x02atq\\x03Rq\\x04.'"),
    ('loads 45/1', '"frozenset({\'q\'})"'),
    ('dumps 45/2', "b'\\x80\\x02c__builtin__\\nfrozenset\\nq\\x00]q\\x01X\\x01\\x00\\x00\\x00qq\\x02a\\x85q\\x03Rq\\x04.'"),
    ('loads 45/2', '"frozenset({\'q\'})"'),
    ('dumps 45/3', "b'\\x80\\x03cbuiltins\\nfrozenset\\nq\\x00]q\\x01X\\x01\\x00\\x00\\x00qq\\x02a\\x85q\\x03Rq\\x04.'"),
    ('loads 45/3', '"frozenset({\'q\'})"'),
    ('dumps 45/4', "b'\\x80\\x04\\x95\\x08\\x00\\x00\\x00\\x00\\x00\\x00\\x00(\\x8c\\x01q\\x94\\x91\\x94.'"),
    ('loads 45/4', '"frozenset({\'q\'})"'),
    ('dumps 45/5', "b'\\x80\\x05\\x95\\x08\\x00\\x00\\x00\\x00\\x00\\x00\\x00(\\x8c\\x01q\\x94\\x91\\x94.'"),
    ('loads 45/5', '"frozenset({\'q\'})"'),
    ('fix_imports 45', "b'\\x80\\x02cbuiltins\\nfrozenset\\nq\\x00]q\\x01X\\x01\\x00\\x00\\x00qq\\x02a\\x85q\\x03Rq\\x04.'"),
    ('dumps 46/0', "b'(lp0\\n(lp1\\nI1\\naI2\\naag1\\na.'"),
    ('loads 46/0', "'[[1, 2], [1, 2]]'"),
    ('dumps 46/1', "b']q\\x00(]q\\x01(K\\x01K\\x02eh\\x01e.'"),
    ('loads 46/1', "'[[1, 2], [1, 2]]'"),
    ('dumps 46/2', "b'\\x80\\x02]q\\x00(]q\\x01(K\\x01K\\x02eh\\x01e.'"),
    ('loads 46/2', "'[[1, 2], [1, 2]]'"),
    ('dumps 46/3', "b'\\x80\\x03]q\\x00(]q\\x01(K\\x01K\\x02eh\\x01e.'"),
    ('loads 46/3', "'[[1, 2], [1, 2]]'"),
    ('dumps 46/4', "b'\\x80\\x04\\x95\\x0f\\x00\\x00\\x00\\x00\\x00\\x00\\x00]\\x94(]\\x94(K\\x01K\\x02eh\\x01e.'"),
    ('loads 46/4', "'[[1, 2], [1, 2]]'"),
    ('dumps 46/5', "b'\\x80\\x05\\x95\\x0f\\x00\\x00\\x00\\x00\\x00\\x00\\x00]\\x94(]\\x94(K\\x01K\\x02eh\\x01e.'"),
    ('loads 46/5', "'[[1, 2], [1, 2]]'"),
    ('fix_imports 46', "b'\\x80\\x02]q\\x00(]q\\x01(K\\x01K\\x02eh\\x01e.'"),
    ('dumps 47/0', "b'(lp0\\ng0\\na.'"),
    ('loads 47/0', "'[[...]]'"),
    ('dumps 47/1', "b']q\\x00h\\x00a.'"),
    ('loads 47/1', "'[[...]]'"),
    ('dumps 47/2', "b'\\x80\\x02]q\\x00h\\x00a.'"),
    ('loads 47/2', "'[[...]]'"),
    ('dumps 47/3', "b'\\x80\\x03]q\\x00h\\x00a.'"),
    ('loads 47/3', "'[[...]]'"),
    ('dumps 47/4', "b'\\x80\\x04\\x95\\x06\\x00\\x00\\x00\\x00\\x00\\x00\\x00]\\x94h\\x00a.'"),
    ('loads 47/4', "'[[...]]'"),
    ('dumps 47/5', "b'\\x80\\x05\\x95\\x06\\x00\\x00\\x00\\x00\\x00\\x00\\x00]\\x94h\\x00a.'"),
    ('loads 47/5', "'[[...]]'"),
    ('fix_imports 47', "b'\\x80\\x02]q\\x00h\\x00a.'"),
    ('dumps 48/0', "b'(dp0\\nVself\\np1\\ng0\\ns.'"),
    ('loads 48/0', '"{\'self\': {...}}"'),
    ('dumps 48/1', "b'}q\\x00X\\x04\\x00\\x00\\x00selfq\\x01h\\x00s.'"),
    ('loads 48/1', '"{\'self\': {...}}"'),
    ('dumps 48/2', "b'\\x80\\x02}q\\x00X\\x04\\x00\\x00\\x00selfq\\x01h\\x00s.'"),
    ('loads 48/2', '"{\'self\': {...}}"'),
    ('dumps 48/3', "b'\\x80\\x03}q\\x00X\\x04\\x00\\x00\\x00selfq\\x01h\\x00s.'"),
    ('loads 48/3', '"{\'self\': {...}}"'),
    ('dumps 48/4', "b'\\x80\\x04\\x95\\r\\x00\\x00\\x00\\x00\\x00\\x00\\x00}\\x94\\x8c\\x04self\\x94h\\x00s.'"),
    ('loads 48/4', '"{\'self\': {...}}"'),
    ('dumps 48/5', "b'\\x80\\x05\\x95\\r\\x00\\x00\\x00\\x00\\x00\\x00\\x00}\\x94\\x8c\\x04self\\x94h\\x00s.'"),
    ('loads 48/5', '"{\'self\': {...}}"'),
    ('fix_imports 48', "b'\\x80\\x02}q\\x00X\\x04\\x00\\x00\\x00selfq\\x01h\\x00s.'"),
    ('dumps 49/0', "b'(((lp0\\nI1\\naI2\\natp1\\ng0\\ntp2\\n.'"),
    ('loads 49/0', "'(([1, 2],), [1, 2])'"),
    ('dumps 49/1', "b'((]q\\x00(K\\x01K\\x02etq\\x01h\\x00tq\\x02.'"),
    ('loads 49/1', "'(([1, 2],), [1, 2])'"),
    ('dumps 49/2', "b'\\x80\\x02]q\\x00(K\\x01K\\x02e\\x85q\\x01h\\x00\\x86q\\x02.'"),
    ('loads 49/2', "'(([1, 2],), [1, 2])'"),
    ('dumps 49/3', "b'\\x80\\x03]q\\x00(K\\x01K\\x02e\\x85q\\x01h\\x00\\x86q\\x02.'"),
    ('loads 49/3', "'(([1, 2],), [1, 2])'"),
    ('dumps 49/4', "b'\\x80\\x04\\x95\\x0f\\x00\\x00\\x00\\x00\\x00\\x00\\x00]\\x94(K\\x01K\\x02e\\x85\\x94h\\x00\\x86\\x94.'"),
    ('loads 49/4', "'(([1, 2],), [1, 2])'"),
    ('dumps 49/5', "b'\\x80\\x05\\x95\\x0f\\x00\\x00\\x00\\x00\\x00\\x00\\x00]\\x94(K\\x01K\\x02e\\x85\\x94h\\x00\\x86\\x94.'"),
    ('loads 49/5', "'(([1, 2],), [1, 2])'"),
    ('fix_imports 49', "b'\\x80\\x02]q\\x00(K\\x01K\\x02e\\x85q\\x01h\\x00\\x86q\\x02.'"),
    ('dumps 50/0', "b'c__builtin__\\nlen\\np0\\n.'"),
    ('loads 50/0', "'<built-in function len>'"),
    ('dumps 50/1', "b'c__builtin__\\nlen\\nq\\x00.'"),
    ('loads 50/1', "'<built-in function len>'"),
    ('dumps 50/2', "b'\\x80\\x02c__builtin__\\nlen\\nq\\x00.'"),
    ('loads 50/2', "'<built-in function len>'"),
    ('dumps 50/3', "b'\\x80\\x03cbuiltins\\nlen\\nq\\x00.'"),
    ('loads 50/3', "'<built-in function len>'"),
    ('dumps 50/4', "b'\\x80\\x04\\x95\\x14\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x08builtins\\x94\\x8c\\x03len\\x94\\x93\\x94.'"),
    ('loads 50/4', "'<built-in function len>'"),
    ('dumps 50/5', "b'\\x80\\x05\\x95\\x14\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x08builtins\\x94\\x8c\\x03len\\x94\\x93\\x94.'"),
    ('loads 50/5', "'<built-in function len>'"),
    ('fix_imports 50', "b'\\x80\\x02cbuiltins\\nlen\\nq\\x00.'"),
    ('dumps 51/0', "b'c__builtin__\\nreduce\\np0\\n.'"),
    ('loads 51/0', "'<built-in function reduce>'"),
    ('dumps 51/1', "b'c__builtin__\\nreduce\\nq\\x00.'"),
    ('loads 51/1', "'<built-in function reduce>'"),
    ('dumps 51/2', "b'\\x80\\x02c__builtin__\\nreduce\\nq\\x00.'"),
    ('loads 51/2', "'<built-in function reduce>'"),
    ('dumps 51/3', "b'\\x80\\x03c_functools\\nreduce\\nq\\x00.'"),
    ('loads 51/3', "'<built-in function reduce>'"),
    ('dumps 51/4', "b'\\x80\\x04\\x95\\x19\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\n_functools\\x94\\x8c\\x06reduce\\x94\\x93\\x94.'"),
    ('loads 51/4', "'<built-in function reduce>'"),
    ('dumps 51/5', "b'\\x80\\x05\\x95\\x19\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\n_functools\\x94\\x8c\\x06reduce\\x94\\x93\\x94.'"),
    ('loads 51/5', "'<built-in function reduce>'"),
    ('fix_imports 51', "b'\\x80\\x02c_functools\\nreduce\\nq\\x00.'"),
    ('dumps 52/0', "b'ccollections\\nOrderedDict\\np0\\n.'"),
    ('loads 52/0', '"<class \'collections.OrderedDict\'>"'),
    ('dumps 52/1', "b'ccollections\\nOrderedDict\\nq\\x00.'"),
    ('loads 52/1', '"<class \'collections.OrderedDict\'>"'),
    ('dumps 52/2', "b'\\x80\\x02ccollections\\nOrderedDict\\nq\\x00.'"),
    ('loads 52/2', '"<class \'collections.OrderedDict\'>"'),
    ('dumps 52/3', "b'\\x80\\x03ccollections\\nOrderedDict\\nq\\x00.'"),
    ('loads 52/3', '"<class \'collections.OrderedDict\'>"'),
    ('dumps 52/4', "b'\\x80\\x04\\x95\\x1f\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x0bcollections\\x94\\x8c\\x0bOrderedDict\\x94\\x93\\x94.'"),
    ('loads 52/4', '"<class \'collections.OrderedDict\'>"'),
    ('dumps 52/5', "b'\\x80\\x05\\x95\\x1f\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x0bcollections\\x94\\x8c\\x0bOrderedDict\\x94\\x93\\x94.'"),
    ('loads 52/5', '"<class \'collections.OrderedDict\'>"'),
    ('fix_imports 52', "b'\\x80\\x02ccollections\\nOrderedDict\\nq\\x00.'"),
    ('dumps 53/0', "b'c__builtin__\\ntype\\np0\\n(Ntp1\\nRp2\\n.'"),
    ('loads 53/0', '"<class \'NoneType\'>"'),
    ('dumps 53/1', "b'c__builtin__\\ntype\\nq\\x00(Ntq\\x01Rq\\x02.'"),
    ('loads 53/1', '"<class \'NoneType\'>"'),
    ('dumps 53/2', "b'\\x80\\x02c__builtin__\\ntype\\nq\\x00N\\x85q\\x01Rq\\x02.'"),
    ('loads 53/2', '"<class \'NoneType\'>"'),
    ('dumps 53/3', "b'\\x80\\x03cbuiltins\\ntype\\nq\\x00N\\x85q\\x01Rq\\x02.'"),
    ('loads 53/3', '"<class \'NoneType\'>"'),
    ('dumps 53/4', "b'\\x80\\x04\\x95\\x1a\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x08builtins\\x94\\x8c\\x04type\\x94\\x93\\x94N\\x85\\x94R\\x94.'"),
    ('loads 53/4', '"<class \'NoneType\'>"'),
    ('dumps 53/5', "b'\\x80\\x05\\x95\\x1a\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x08builtins\\x94\\x8c\\x04type\\x94\\x93\\x94N\\x85\\x94R\\x94.'"),
    ('loads 53/5', '"<class \'NoneType\'>"'),
    ('fix_imports 53', "b'\\x80\\x02cbuiltins\\ntype\\nq\\x00N\\x85q\\x01Rq\\x02.'"),
    ('dumps 54/0', "b'c__builtin__\\ntype\\np0\\n(c__builtin__\\nEllipsis\\np1\\ntp2\\nRp3\\n.'"),
    ('loads 54/0', '"<class \'ellipsis\'>"'),
    ('dumps 54/1', "b'c__builtin__\\ntype\\nq\\x00(c__builtin__\\nEllipsis\\nq\\x01tq\\x02Rq\\x03.'"),
    ('loads 54/1', '"<class \'ellipsis\'>"'),
    ('dumps 54/2', "b'\\x80\\x02c__builtin__\\ntype\\nq\\x00c__builtin__\\nEllipsis\\nq\\x01\\x85q\\x02Rq\\x03.'"),
    ('loads 54/2', '"<class \'ellipsis\'>"'),
    ('dumps 54/3', "b'\\x80\\x03cbuiltins\\ntype\\nq\\x00cbuiltins\\nEllipsis\\nq\\x01\\x85q\\x02Rq\\x03.'"),
    ('loads 54/3', '"<class \'ellipsis\'>"'),
    ('dumps 54/4', "b'\\x80\\x04\\x95(\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x08builtins\\x94\\x8c\\x04type\\x94\\x93\\x94h\\x00\\x8c\\x08Ellipsis\\x94\\x93\\x94\\x85\\x94R\\x94.'"),
    ('loads 54/4', '"<class \'ellipsis\'>"'),
    ('dumps 54/5', "b'\\x80\\x05\\x95(\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x08builtins\\x94\\x8c\\x04type\\x94\\x93\\x94h\\x00\\x8c\\x08Ellipsis\\x94\\x93\\x94\\x85\\x94R\\x94.'"),
    ('loads 54/5', '"<class \'ellipsis\'>"'),
    ('fix_imports 54', "b'\\x80\\x02cbuiltins\\ntype\\nq\\x00cbuiltins\\nEllipsis\\nq\\x01\\x85q\\x02Rq\\x03.'"),
    ('dumps 55/0', "b'c__builtin__\\ntype\\np0\\n(c__builtin__\\nNotImplemented\\np1\\ntp2\\nRp3\\n.'"),
    ('loads 55/0', '"<class \'NotImplementedType\'>"'),
    ('dumps 55/1', "b'c__builtin__\\ntype\\nq\\x00(c__builtin__\\nNotImplemented\\nq\\x01tq\\x02Rq\\x03.'"),
    ('loads 55/1', '"<class \'NotImplementedType\'>"'),
    ('dumps 55/2', "b'\\x80\\x02c__builtin__\\ntype\\nq\\x00c__builtin__\\nNotImplemented\\nq\\x01\\x85q\\x02Rq\\x03.'"),
    ('loads 55/2', '"<class \'NotImplementedType\'>"'),
    ('dumps 55/3', "b'\\x80\\x03cbuiltins\\ntype\\nq\\x00cbuiltins\\nNotImplemented\\nq\\x01\\x85q\\x02Rq\\x03.'"),
    ('loads 55/3', '"<class \'NotImplementedType\'>"'),
    ('dumps 55/4', "b'\\x80\\x04\\x95.\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x08builtins\\x94\\x8c\\x04type\\x94\\x93\\x94h\\x00\\x8c\\x0eNotImplemented\\x94\\x93\\x94\\x85\\x94R\\x94.'"),
    ('loads 55/4', '"<class \'NotImplementedType\'>"'),
    ('dumps 55/5', "b'\\x80\\x05\\x95.\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x08builtins\\x94\\x8c\\x04type\\x94\\x93\\x94h\\x00\\x8c\\x0eNotImplemented\\x94\\x93\\x94\\x85\\x94R\\x94.'"),
    ('loads 55/5', '"<class \'NotImplementedType\'>"'),
    ('fix_imports 55', "b'\\x80\\x02cbuiltins\\ntype\\nq\\x00cbuiltins\\nNotImplemented\\nq\\x01\\x85q\\x02Rq\\x03.'"),
    ('dumps 56/0', "b'c__builtin__\\nEllipsis\\np0\\n.'"),
    ('loads 56/0', "'Ellipsis'"),
    ('dumps 56/1', "b'c__builtin__\\nEllipsis\\nq\\x00.'"),
    ('loads 56/1', "'Ellipsis'"),
    ('dumps 56/2', "b'\\x80\\x02c__builtin__\\nEllipsis\\nq\\x00.'"),
    ('loads 56/2', "'Ellipsis'"),
    ('dumps 56/3', "b'\\x80\\x03cbuiltins\\nEllipsis\\nq\\x00.'"),
    ('loads 56/3', "'Ellipsis'"),
    ('dumps 56/4', "b'\\x80\\x04\\x95\\x19\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x08builtins\\x94\\x8c\\x08Ellipsis\\x94\\x93\\x94.'"),
    ('loads 56/4', "'Ellipsis'"),
    ('dumps 56/5', "b'\\x80\\x05\\x95\\x19\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x08builtins\\x94\\x8c\\x08Ellipsis\\x94\\x93\\x94.'"),
    ('loads 56/5', "'Ellipsis'"),
    ('fix_imports 56', "b'\\x80\\x02cbuiltins\\nEllipsis\\nq\\x00.'"),
    ('dumps 57/0', "b'c__builtin__\\nNotImplemented\\np0\\n.'"),
    ('loads 57/0', "'NotImplemented'"),
    ('dumps 57/1', "b'c__builtin__\\nNotImplemented\\nq\\x00.'"),
    ('loads 57/1', "'NotImplemented'"),
    ('dumps 57/2', "b'\\x80\\x02c__builtin__\\nNotImplemented\\nq\\x00.'"),
    ('loads 57/2', "'NotImplemented'"),
    ('dumps 57/3', "b'\\x80\\x03cbuiltins\\nNotImplemented\\nq\\x00.'"),
    ('loads 57/3', "'NotImplemented'"),
    ('dumps 57/4', "b'\\x80\\x04\\x95\\x1f\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x08builtins\\x94\\x8c\\x0eNotImplemented\\x94\\x93\\x94.'"),
    ('loads 57/4', "'NotImplemented'"),
    ('dumps 57/5', "b'\\x80\\x05\\x95\\x1f\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x08builtins\\x94\\x8c\\x0eNotImplemented\\x94\\x93\\x94.'"),
    ('loads 57/5', "'NotImplemented'"),
    ('fix_imports 57', "b'\\x80\\x02cbuiltins\\nNotImplemented\\nq\\x00.'"),
    ('dumps 58/0', "b'c__builtin__\\nlong\\np0\\n.'"),
    ('loads 58/0', '"<class \'int\'>"'),
    ('dumps 58/1', "b'c__builtin__\\nlong\\nq\\x00.'"),
    ('loads 58/1', '"<class \'int\'>"'),
    ('dumps 58/2', "b'\\x80\\x02c__builtin__\\nlong\\nq\\x00.'"),
    ('loads 58/2', '"<class \'int\'>"'),
    ('dumps 58/3', "b'\\x80\\x03cbuiltins\\nint\\nq\\x00.'"),
    ('loads 58/3', '"<class \'int\'>"'),
    ('dumps 58/4', "b'\\x80\\x04\\x95\\x14\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x08builtins\\x94\\x8c\\x03int\\x94\\x93\\x94.'"),
    ('loads 58/4', '"<class \'int\'>"'),
    ('dumps 58/5', "b'\\x80\\x05\\x95\\x14\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x08builtins\\x94\\x8c\\x03int\\x94\\x93\\x94.'"),
    ('loads 58/5', '"<class \'int\'>"'),
    ('fix_imports 58', "b'\\x80\\x02cbuiltins\\nint\\nq\\x00.'"),
    ('dumps 59/0', "b'c__builtin__\\nobject\\np0\\n.'"),
    ('loads 59/0', '"<class \'object\'>"'),
    ('dumps 59/1', "b'c__builtin__\\nobject\\nq\\x00.'"),
    ('loads 59/1', '"<class \'object\'>"'),
    ('dumps 59/2', "b'\\x80\\x02c__builtin__\\nobject\\nq\\x00.'"),
    ('loads 59/2', '"<class \'object\'>"'),
    ('dumps 59/3', "b'\\x80\\x03cbuiltins\\nobject\\nq\\x00.'"),
    ('loads 59/3', '"<class \'object\'>"'),
    ('dumps 59/4', "b'\\x80\\x04\\x95\\x17\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x08builtins\\x94\\x8c\\x06object\\x94\\x93\\x94.'"),
    ('loads 59/4', '"<class \'object\'>"'),
    ('dumps 59/5', "b'\\x80\\x05\\x95\\x17\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x08builtins\\x94\\x8c\\x06object\\x94\\x93\\x94.'"),
    ('loads 59/5', '"<class \'object\'>"'),
    ('fix_imports 59', "b'\\x80\\x02cbuiltins\\nobject\\nq\\x00.'"),
    ('dumps 60/0', "b'ccopy_reg\\n_reconstructor\\np0\\n(cpkmod\\nPlain\\np1\\nc__builtin__\\nobject\\np2\\nNtp3\\nRp4\\n(dp5\\nVa\\np6\\nI5\\nsb.'"),
    ('loads 60/0', "('<pkmod.Plain object at ADDR>', [('a', 5)])"),
    ('dumps 60/1', "b'ccopy_reg\\n_reconstructor\\nq\\x00(cpkmod\\nPlain\\nq\\x01c__builtin__\\nobject\\nq\\x02Ntq\\x03Rq\\x04}q\\x05X\\x01\\x00\\x00\\x00aq\\x06K\\x05sb.'"),
    ('loads 60/1', "('<pkmod.Plain object at ADDR>', [('a', 5)])"),
    ('dumps 60/2', "b'\\x80\\x02cpkmod\\nPlain\\nq\\x00)\\x81q\\x01}q\\x02X\\x01\\x00\\x00\\x00aq\\x03K\\x05sb.'"),
    ('loads 60/2', "('<pkmod.Plain object at ADDR>', [('a', 5)])"),
    ('dumps 60/3', "b'\\x80\\x03cpkmod\\nPlain\\nq\\x00)\\x81q\\x01}q\\x02X\\x01\\x00\\x00\\x00aq\\x03K\\x05sb.'"),
    ('loads 60/3', "('<pkmod.Plain object at ADDR>', [('a', 5)])"),
    ('dumps 60/4', "b'\\x80\\x04\\x95 \\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05pkmod\\x94\\x8c\\x05Plain\\x94\\x93\\x94)\\x81\\x94}\\x94\\x8c\\x01a\\x94K\\x05sb.'"),
    ('loads 60/4', "('<pkmod.Plain object at ADDR>', [('a', 5)])"),
    ('dumps 60/5', "b'\\x80\\x05\\x95 \\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05pkmod\\x94\\x8c\\x05Plain\\x94\\x93\\x94)\\x81\\x94}\\x94\\x8c\\x01a\\x94K\\x05sb.'"),
    ('loads 60/5', "('<pkmod.Plain object at ADDR>', [('a', 5)])"),
    ('fix_imports 60', "b'\\x80\\x02cpkmod\\nPlain\\nq\\x00)\\x81q\\x01}q\\x02X\\x01\\x00\\x00\\x00aq\\x03K\\x05sb.'"),
    ('dumps 61/0', "'TypeError: a class that defines __slots__ without defining __getstate__ cannot be pickled'"),
    ('loads 61/0', "'TypeError: a class that defines __slots__ without defining __getstate__ cannot be pickled'"),
    ('dumps 61/1', "'TypeError: a class that defines __slots__ without defining __getstate__ cannot be pickled'"),
    ('loads 61/1', "'TypeError: a class that defines __slots__ without defining __getstate__ cannot be pickled'"),
    ('dumps 61/2', "b'\\x80\\x02cpkmod\\nSlotted\\nq\\x00)\\x81q\\x01N}q\\x02(X\\x01\\x00\\x00\\x00xq\\x03K\\x01X\\x01\\x00\\x00\\x00yq\\x04]q\\x05K\\x02au\\x86q\\x06b.'"),
    ('loads 61/2', "'<pkmod.Slotted object at ADDR>'"),
    ('dumps 61/3', "b'\\x80\\x03cpkmod\\nSlotted\\nq\\x00)\\x81q\\x01N}q\\x02(X\\x01\\x00\\x00\\x00xq\\x03K\\x01X\\x01\\x00\\x00\\x00yq\\x04]q\\x05K\\x02au\\x86q\\x06b.'"),
    ('loads 61/3', "'<pkmod.Slotted object at ADDR>'"),
    ('dumps 61/4', "b'\\x80\\x04\\x95/\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05pkmod\\x94\\x8c\\x07Slotted\\x94\\x93\\x94)\\x81\\x94N}\\x94(\\x8c\\x01x\\x94K\\x01\\x8c\\x01y\\x94]\\x94K\\x02au\\x86\\x94b.'"),
    ('loads 61/4', "'<pkmod.Slotted object at ADDR>'"),
    ('dumps 61/5', "b'\\x80\\x05\\x95/\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05pkmod\\x94\\x8c\\x07Slotted\\x94\\x93\\x94)\\x81\\x94N}\\x94(\\x8c\\x01x\\x94K\\x01\\x8c\\x01y\\x94]\\x94K\\x02au\\x86\\x94b.'"),
    ('loads 61/5', "'<pkmod.Slotted object at ADDR>'"),
    ('fix_imports 61', "b'\\x80\\x02cpkmod\\nSlotted\\nq\\x00)\\x81q\\x01N}q\\x02(X\\x01\\x00\\x00\\x00xq\\x03K\\x01X\\x01\\x00\\x00\\x00yq\\x04]q\\x05K\\x02au\\x86q\\x06b.'"),
    ('dumps 62/0', "b'cpkmod\\nReduced\\np0\\n((lp1\\nI1\\natp2\\nRp3\\n(dp4\\nVextra\\np5\\nI3\\nsb.'"),
    ('loads 62/0', "('<pkmod.Reduced object at ADDR>', [('extra', 3), ('v', [1])])"),
    ('dumps 62/1', "b'cpkmod\\nReduced\\nq\\x00(]q\\x01K\\x01atq\\x02Rq\\x03}q\\x04X\\x05\\x00\\x00\\x00extraq\\x05K\\x03sb.'"),
    ('loads 62/1', "('<pkmod.Reduced object at ADDR>', [('extra', 3), ('v', [1])])"),
    ('dumps 62/2', "b'\\x80\\x02cpkmod\\nReduced\\nq\\x00]q\\x01K\\x01a\\x85q\\x02Rq\\x03}q\\x04X\\x05\\x00\\x00\\x00extraq\\x05K\\x03sb.'"),
    ('loads 62/2', "('<pkmod.Reduced object at ADDR>', [('extra', 3), ('v', [1])])"),
    ('dumps 62/3', "b'\\x80\\x03cpkmod\\nReduced\\nq\\x00]q\\x01K\\x01a\\x85q\\x02Rq\\x03}q\\x04X\\x05\\x00\\x00\\x00extraq\\x05K\\x03sb.'"),
    ('loads 62/3', "('<pkmod.Reduced object at ADDR>', [('extra', 3), ('v', [1])])"),
    ('dumps 62/4', "b'\\x80\\x04\\x95,\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05pkmod\\x94\\x8c\\x07Reduced\\x94\\x93\\x94]\\x94K\\x01a\\x85\\x94R\\x94}\\x94\\x8c\\x05extra\\x94K\\x03sb.'"),
    ('loads 62/4', "('<pkmod.Reduced object at ADDR>', [('extra', 3), ('v', [1])])"),
    ('dumps 62/5', "b'\\x80\\x05\\x95,\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05pkmod\\x94\\x8c\\x07Reduced\\x94\\x93\\x94]\\x94K\\x01a\\x85\\x94R\\x94}\\x94\\x8c\\x05extra\\x94K\\x03sb.'"),
    ('loads 62/5', "('<pkmod.Reduced object at ADDR>', [('extra', 3), ('v', [1])])"),
    ('fix_imports 62', "b'\\x80\\x02cpkmod\\nReduced\\nq\\x00]q\\x01K\\x01a\\x85q\\x02Rq\\x03}q\\x04X\\x05\\x00\\x00\\x00extraq\\x05K\\x03sb.'"),
    ('dumps 63/0', "b'ccopy_reg\\n_reconstructor\\np0\\n(cpkmod\\nNewArgs\\np1\\nc__builtin__\\nobject\\np2\\nNtp3\\nRp4\\n(dp5\\nVab\\np6\\n(I4\\nI5\\ntp7\\nsb.'"),
    ('loads 63/0', "('<pkmod.NewArgs object at ADDR>', [('ab', (4, 5))])"),
    ('dumps 63/1', "b'ccopy_reg\\n_reconstructor\\nq\\x00(cpkmod\\nNewArgs\\nq\\x01c__builtin__\\nobject\\nq\\x02Ntq\\x03Rq\\x04}q\\x05X\\x02\\x00\\x00\\x00abq\\x06(K\\x04K\\x05tq\\x07sb.'"),
    ('loads 63/1', "('<pkmod.NewArgs object at ADDR>', [('ab', (4, 5))])"),
    ('dumps 63/2', "b'\\x80\\x02cfunctools\\npartial\\nq\\x00c__builtin__\\ngetattr\\nq\\x01cpkmod\\nNewArgs\\nX\\x07\\x00\\x00\\x00__new__q\\x02\\x86Rq\\x03\\x85q\\x04Rq\\x05(h\\x03cpkmod\\nNewArgs\\nq\\x06K\\x04\\x86q\\x07}q\\x08X\\x01\\x00\\x00\\x00bq\\tK\\x05sNtq\\nb)Rq\\x0b}q\\x0cX\\x02\\x00\\x00\\x00abq\\rK\\x04K\\x05\\x86q\\x0esb.'"),
    ('loads 63/2', "('<pkmod.NewArgs object at ADDR>', [('ab', (4, 5))])"),
    ('dumps 63/3', "b'\\x80\\x03cfunctools\\npartial\\nq\\x00cbuiltins\\ngetattr\\nq\\x01cpkmod\\nNewArgs\\nX\\x07\\x00\\x00\\x00__new__q\\x02\\x86Rq\\x03\\x85q\\x04Rq\\x05(h\\x03cpkmod\\nNewArgs\\nq\\x06K\\x04\\x86q\\x07}q\\x08X\\x01\\x00\\x00\\x00bq\\tK\\x05sNtq\\nb)Rq\\x0b}q\\x0cX\\x02\\x00\\x00\\x00abq\\rK\\x04K\\x05\\x86q\\x0esb.'"),
    ('loads 63/3', "('<pkmod.NewArgs object at ADDR>', [('ab', (4, 5))])"),
    ('dumps 63/4', "b'\\x80\\x04\\x953\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05pkmod\\x94\\x8c\\x07NewArgs\\x94\\x93\\x94K\\x04\\x85\\x94}\\x94\\x8c\\x01b\\x94K\\x05s\\x92\\x94}\\x94\\x8c\\x02ab\\x94K\\x04K\\x05\\x86\\x94sb.'"),
    ('loads 63/4', "('<pkmod.NewArgs object at ADDR>', [('ab', (4, 5))])"),
    ('dumps 63/5', "b'\\x80\\x05\\x953\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05pkmod\\x94\\x8c\\x07NewArgs\\x94\\x93\\x94K\\x04\\x85\\x94}\\x94\\x8c\\x01b\\x94K\\x05s\\x92\\x94}\\x94\\x8c\\x02ab\\x94K\\x04K\\x05\\x86\\x94sb.'"),
    ('loads 63/5', "('<pkmod.NewArgs object at ADDR>', [('ab', (4, 5))])"),
    ('fix_imports 63', "b'\\x80\\x02cfunctools\\npartial\\nq\\x00cbuiltins\\ngetattr\\nq\\x01cpkmod\\nNewArgs\\nX\\x07\\x00\\x00\\x00__new__q\\x02\\x86Rq\\x03\\x85q\\x04Rq\\x05(h\\x03cpkmod\\nNewArgs\\nq\\x06K\\x04\\x86q\\x07}q\\x08X\\x01\\x00\\x00\\x00bq\\tK\\x05sNtq\\nb)Rq\\x0b}q\\x0cX\\x02\\x00\\x00\\x00abq\\rK\\x04K\\x05\\x86q\\x0esb.'"),
    ('dumps 64/0', "b'ccopy_reg\\n_reconstructor\\np0\\n(cpkmod\\nNewArgs2\\np1\\nc__builtin__\\nlong\\np2\\nI7\\ntp3\\nRp4\\n.'"),
    ('loads 64/0', "('7', [])"),
    ('dumps 64/1', "b'ccopy_reg\\n_reconstructor\\nq\\x00(cpkmod\\nNewArgs2\\nq\\x01c__builtin__\\nlong\\nq\\x02K\\x07tq\\x03Rq\\x04.'"),
    ('loads 64/1', "('7', [])"),
    ('dumps 64/2', "b'\\x80\\x02cpkmod\\nNewArgs2\\nq\\x00K\\x07\\x85q\\x01\\x81q\\x02.'"),
    ('loads 64/2', "('7', [])"),
    ('dumps 64/3', "b'\\x80\\x03cpkmod\\nNewArgs2\\nq\\x00K\\x07\\x85q\\x01\\x81q\\x02.'"),
    ('loads 64/3', "('7', [])"),
    ('dumps 64/4', "b'\\x80\\x04\\x95\\x1c\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05pkmod\\x94\\x8c\\x08NewArgs2\\x94\\x93\\x94K\\x07\\x85\\x94\\x81\\x94.'"),
    ('loads 64/4', "('7', [])"),
    ('dumps 64/5', "b'\\x80\\x05\\x95\\x1c\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05pkmod\\x94\\x8c\\x08NewArgs2\\x94\\x93\\x94K\\x07\\x85\\x94\\x81\\x94.'"),
    ('loads 64/5', "('7', [])"),
    ('fix_imports 64', "b'\\x80\\x02cpkmod\\nNewArgs2\\nq\\x00K\\x07\\x85q\\x01\\x81q\\x02.'"),
    ('dumps 65/0', "b'ccopy_reg\\n_reconstructor\\np0\\n(cpkmod\\nState\\np1\\nc__builtin__\\nobject\\np2\\nNtp3\\nRp4\\n(Vs\\np5\\nI1\\ntp6\\nb.'"),
    ('loads 65/0', "('<pkmod.State object at ADDR>', [('st', ('s', 1))])"),
    ('dumps 65/1', "b'ccopy_reg\\n_reconstructor\\nq\\x00(cpkmod\\nState\\nq\\x01c__builtin__\\nobject\\nq\\x02Ntq\\x03Rq\\x04(X\\x01\\x00\\x00\\x00sq\\x05K\\x01tq\\x06b.'"),
    ('loads 65/1', "('<pkmod.State object at ADDR>', [('st', ('s', 1))])"),
    ('dumps 65/2', "b'\\x80\\x02cpkmod\\nState\\nq\\x00)\\x81q\\x01X\\x01\\x00\\x00\\x00sq\\x02K\\x01\\x86q\\x03b.'"),
    ('loads 65/2', "('<pkmod.State object at ADDR>', [('st', ('s', 1))])"),
    ('dumps 65/3', "b'\\x80\\x03cpkmod\\nState\\nq\\x00)\\x81q\\x01X\\x01\\x00\\x00\\x00sq\\x02K\\x01\\x86q\\x03b.'"),
    ('loads 65/3', "('<pkmod.State object at ADDR>', [('st', ('s', 1))])"),
    ('dumps 65/4', "b'\\x80\\x04\\x95\\x1f\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05pkmod\\x94\\x8c\\x05State\\x94\\x93\\x94)\\x81\\x94\\x8c\\x01s\\x94K\\x01\\x86\\x94b.'"),
    ('loads 65/4', "('<pkmod.State object at ADDR>', [('st', ('s', 1))])"),
    ('dumps 65/5', "b'\\x80\\x05\\x95\\x1f\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05pkmod\\x94\\x8c\\x05State\\x94\\x93\\x94)\\x81\\x94\\x8c\\x01s\\x94K\\x01\\x86\\x94b.'"),
    ('loads 65/5', "('<pkmod.State object at ADDR>', [('st', ('s', 1))])"),
    ('fix_imports 65', "b'\\x80\\x02cpkmod\\nState\\nq\\x00)\\x81q\\x01X\\x01\\x00\\x00\\x00sq\\x02K\\x01\\x86q\\x03b.'"),
    ('dumps 66/0', "b'c__builtin__\\ngetattr\\np0\\n(cpkmod\\nOuter\\nVInner\\np1\\ntRp2\\n.'"),
    ('loads 66/0', '"<class \'pkmod.Outer.Inner\'>"'),
    ('dumps 66/1', "b'c__builtin__\\ngetattr\\nq\\x00(cpkmod\\nOuter\\nX\\x05\\x00\\x00\\x00Innerq\\x01tRq\\x02.'"),
    ('loads 66/1', '"<class \'pkmod.Outer.Inner\'>"'),
    ('dumps 66/2', "b'\\x80\\x02c__builtin__\\ngetattr\\nq\\x00cpkmod\\nOuter\\nX\\x05\\x00\\x00\\x00Innerq\\x01\\x86Rq\\x02.'"),
    ('loads 66/2', '"<class \'pkmod.Outer.Inner\'>"'),
    ('dumps 66/3', "b'\\x80\\x03cbuiltins\\ngetattr\\nq\\x00cpkmod\\nOuter\\nX\\x05\\x00\\x00\\x00Innerq\\x01\\x86Rq\\x02.'"),
    ('loads 66/3', '"<class \'pkmod.Outer.Inner\'>"'),
    ('dumps 66/4', "b'\\x80\\x04\\x95\\x19\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05pkmod\\x94\\x8c\\x0bOuter.Inner\\x94\\x93\\x94.'"),
    ('loads 66/4', '"<class \'pkmod.Outer.Inner\'>"'),
    ('dumps 66/5', "b'\\x80\\x05\\x95\\x19\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05pkmod\\x94\\x8c\\x0bOuter.Inner\\x94\\x93\\x94.'"),
    ('loads 66/5', '"<class \'pkmod.Outer.Inner\'>"'),
    ('fix_imports 66', "b'\\x80\\x02cbuiltins\\ngetattr\\nq\\x00cpkmod\\nOuter\\nX\\x05\\x00\\x00\\x00Innerq\\x01\\x86Rq\\x02.'"),
    ('dumps 67/0', "b'ccopy_reg\\n_reconstructor\\np0\\n(c__builtin__\\ngetattr\\np1\\n(cpkmod\\nOuter\\nVInner\\np2\\ntRp3\\nc__builtin__\\nobject\\np4\\nNtp5\\nRp6\\n.'"),
    ('loads 67/0', "('<pkmod.Outer.Inner object at ADDR>', [])"),
    ('dumps 67/1', "b'ccopy_reg\\n_reconstructor\\nq\\x00(c__builtin__\\ngetattr\\nq\\x01(cpkmod\\nOuter\\nX\\x05\\x00\\x00\\x00Innerq\\x02tRq\\x03c__builtin__\\nobject\\nq\\x04Ntq\\x05Rq\\x06.'"),
    ('loads 67/1', "('<pkmod.Outer.Inner object at ADDR>', [])"),
    ('dumps 67/2', "b'\\x80\\x02c__builtin__\\ngetattr\\nq\\x00cpkmod\\nOuter\\nX\\x05\\x00\\x00\\x00Innerq\\x01\\x86Rq\\x02)\\x81q\\x03.'"),
    ('loads 67/2', "('<pkmod.Outer.Inner object at ADDR>', [])"),
    ('dumps 67/3', "b'\\x80\\x03cbuiltins\\ngetattr\\nq\\x00cpkmod\\nOuter\\nX\\x05\\x00\\x00\\x00Innerq\\x01\\x86Rq\\x02)\\x81q\\x03.'"),
    ('loads 67/3', "('<pkmod.Outer.Inner object at ADDR>', [])"),
    ('dumps 67/4', "b'\\x80\\x04\\x95\\x1c\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05pkmod\\x94\\x8c\\x0bOuter.Inner\\x94\\x93\\x94)\\x81\\x94.'"),
    ('loads 67/4', "('<pkmod.Outer.Inner object at ADDR>', [])"),
    ('dumps 67/5', "b'\\x80\\x05\\x95\\x1c\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05pkmod\\x94\\x8c\\x0bOuter.Inner\\x94\\x93\\x94)\\x81\\x94.'"),
    ('loads 67/5', "('<pkmod.Outer.Inner object at ADDR>', [])"),
    ('fix_imports 67', "b'\\x80\\x02cbuiltins\\ngetattr\\nq\\x00cpkmod\\nOuter\\nX\\x05\\x00\\x00\\x00Innerq\\x01\\x86Rq\\x02)\\x81q\\x03.'"),
    ('dumps 68/0', "b'ccopy_reg\\n_reconstructor\\np0\\n(cpkmod\\nListSub\\np1\\nc__builtin__\\nlist\\np2\\n(lp3\\nI1\\naI2\\natp4\\nRp5\\n.'"),
    ('loads 68/0', "('[1, 2]', [])"),
    ('dumps 68/1', "b'ccopy_reg\\n_reconstructor\\nq\\x00(cpkmod\\nListSub\\nq\\x01c__builtin__\\nlist\\nq\\x02]q\\x03(K\\x01K\\x02etq\\x04Rq\\x05.'"),
    ('loads 68/1', "('[1, 2]', [])"),
    ('dumps 68/2', "b'\\x80\\x02cpkmod\\nListSub\\nq\\x00)\\x81q\\x01(K\\x01K\\x02e.'"),
    ('loads 68/2', "('[1, 2]', [])"),
    ('dumps 68/3', "b'\\x80\\x03cpkmod\\nListSub\\nq\\x00)\\x81q\\x01(K\\x01K\\x02e.'"),
    ('loads 68/3', "('[1, 2]', [])"),
    ('dumps 68/4', "b'\\x80\\x04\\x95\\x1e\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05pkmod\\x94\\x8c\\x07ListSub\\x94\\x93\\x94)\\x81\\x94(K\\x01K\\x02e.'"),
    ('loads 68/4', "('[1, 2]', [])"),
    ('dumps 68/5', "b'\\x80\\x05\\x95\\x1e\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05pkmod\\x94\\x8c\\x07ListSub\\x94\\x93\\x94)\\x81\\x94(K\\x01K\\x02e.'"),
    ('loads 68/5', "('[1, 2]', [])"),
    ('fix_imports 68', "b'\\x80\\x02cpkmod\\nListSub\\nq\\x00)\\x81q\\x01(K\\x01K\\x02e.'"),
    ('dumps 69/0', "b'ccopy_reg\\n_reconstructor\\np0\\n(cpkmod\\nDictSub\\np1\\nc__builtin__\\ndict\\np2\\n(dp3\\nVk\\np4\\nI1\\nstp5\\nRp6\\n.'"),
    ('loads 69/0', '("{\'k\': 1}", [])'),
    ('dumps 69/1', "b'ccopy_reg\\n_reconstructor\\nq\\x00(cpkmod\\nDictSub\\nq\\x01c__builtin__\\ndict\\nq\\x02}q\\x03X\\x01\\x00\\x00\\x00kq\\x04K\\x01stq\\x05Rq\\x06.'"),
    ('loads 69/1', '("{\'k\': 1}", [])'),
    ('dumps 69/2', "b'\\x80\\x02cpkmod\\nDictSub\\nq\\x00)\\x81q\\x01X\\x01\\x00\\x00\\x00kq\\x02K\\x01s.'"),
    ('loads 69/2', '("{\'k\': 1}", [])'),
    ('dumps 69/3', "b'\\x80\\x03cpkmod\\nDictSub\\nq\\x00)\\x81q\\x01X\\x01\\x00\\x00\\x00kq\\x02K\\x01s.'"),
    ('loads 69/3', '("{\'k\': 1}", [])'),
    ('dumps 69/4', "b'\\x80\\x04\\x95\\x1f\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05pkmod\\x94\\x8c\\x07DictSub\\x94\\x93\\x94)\\x81\\x94\\x8c\\x01k\\x94K\\x01s.'"),
    ('loads 69/4', '("{\'k\': 1}", [])'),
    ('dumps 69/5', "b'\\x80\\x05\\x95\\x1f\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05pkmod\\x94\\x8c\\x07DictSub\\x94\\x93\\x94)\\x81\\x94\\x8c\\x01k\\x94K\\x01s.'"),
    ('loads 69/5', '("{\'k\': 1}", [])'),
    ('fix_imports 69', "b'\\x80\\x02cpkmod\\nDictSub\\nq\\x00)\\x81q\\x01X\\x01\\x00\\x00\\x00kq\\x02K\\x01s.'"),
    ('dumps 70/0', "b'cpkmod\\nGLOBAL_VALUE\\np0\\n.'"),
    ('loads 70/0', "('<pkmod.StrReduce object at ADDR>', [])"),
    ('dumps 70/1', "b'cpkmod\\nGLOBAL_VALUE\\nq\\x00.'"),
    ('loads 70/1', "('<pkmod.StrReduce object at ADDR>', [])"),
    ('dumps 70/2', "b'\\x80\\x02cpkmod\\nGLOBAL_VALUE\\nq\\x00.'"),
    ('loads 70/2', "('<pkmod.StrReduce object at ADDR>', [])"),
    ('dumps 70/3', "b'\\x80\\x03cpkmod\\nGLOBAL_VALUE\\nq\\x00.'"),
    ('loads 70/3', "('<pkmod.StrReduce object at ADDR>', [])"),
    ('dumps 70/4', "b'\\x80\\x04\\x95\\x1a\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05pkmod\\x94\\x8c\\x0cGLOBAL_VALUE\\x94\\x93\\x94.'"),
    ('loads 70/4', "('<pkmod.StrReduce object at ADDR>', [])"),
    ('dumps 70/5', "b'\\x80\\x05\\x95\\x1a\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05pkmod\\x94\\x8c\\x0cGLOBAL_VALUE\\x94\\x93\\x94.'"),
    ('loads 70/5', "('<pkmod.StrReduce object at ADDR>', [])"),
    ('fix_imports 70', "b'\\x80\\x02cpkmod\\nGLOBAL_VALUE\\nq\\x00.'"),
    ('dumps 71/0', "b'cpkmod\\nfunc\\np0\\n.'"),
    ('loads 71/0', "('<function func at ADDR>', [])"),
    ('dumps 71/1', "b'cpkmod\\nfunc\\nq\\x00.'"),
    ('loads 71/1', "('<function func at ADDR>', [])"),
    ('dumps 71/2', "b'\\x80\\x02cpkmod\\nfunc\\nq\\x00.'"),
    ('loads 71/2', "('<function func at ADDR>', [])"),
    ('dumps 71/3', "b'\\x80\\x03cpkmod\\nfunc\\nq\\x00.'"),
    ('loads 71/3', "('<function func at ADDR>', [])"),
    ('dumps 71/4', "b'\\x80\\x04\\x95\\x12\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05pkmod\\x94\\x8c\\x04func\\x94\\x93\\x94.'"),
    ('loads 71/4', "('<function func at ADDR>', [])"),
    ('dumps 71/5', "b'\\x80\\x05\\x95\\x12\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05pkmod\\x94\\x8c\\x04func\\x94\\x93\\x94.'"),
    ('loads 71/5', "('<function func at ADDR>', [])"),
    ('fix_imports 71', "b'\\x80\\x02cpkmod\\nfunc\\nq\\x00.'"),
    ('dumps 72/0', "b'c__builtin__\\ncomplex\\np0\\n(F1.0\\nF2.0\\ntp1\\nRp2\\n.'"),
    ('loads 72/0', "'(1+2j)'"),
    ('dumps 72/1', "b'c__builtin__\\ncomplex\\nq\\x00(G?\\xf0\\x00\\x00\\x00\\x00\\x00\\x00G@\\x00\\x00\\x00\\x00\\x00\\x00\\x00tq\\x01Rq\\x02.'"),
    ('loads 72/1', "'(1+2j)'"),
    ('dumps 72/2', "b'\\x80\\x02c__builtin__\\ncomplex\\nq\\x00G?\\xf0\\x00\\x00\\x00\\x00\\x00\\x00G@\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x86q\\x01Rq\\x02.'"),
    ('loads 72/2', "'(1+2j)'"),
    ('dumps 72/3', "b'\\x80\\x03cbuiltins\\ncomplex\\nq\\x00G?\\xf0\\x00\\x00\\x00\\x00\\x00\\x00G@\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x86q\\x01Rq\\x02.'"),
    ('loads 72/3', "'(1+2j)'"),
    ('dumps 72/4', "b'\\x80\\x04\\x95.\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x08builtins\\x94\\x8c\\x07complex\\x94\\x93\\x94G?\\xf0\\x00\\x00\\x00\\x00\\x00\\x00G@\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x86\\x94R\\x94.'"),
    ('loads 72/4', "'(1+2j)'"),
    ('dumps 72/5', "b'\\x80\\x05\\x95.\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x08builtins\\x94\\x8c\\x07complex\\x94\\x93\\x94G?\\xf0\\x00\\x00\\x00\\x00\\x00\\x00G@\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x86\\x94R\\x94.'"),
    ('loads 72/5', "'(1+2j)'"),
    ('fix_imports 72', "b'\\x80\\x02cbuiltins\\ncomplex\\nq\\x00G?\\xf0\\x00\\x00\\x00\\x00\\x00\\x00G@\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x86q\\x01Rq\\x02.'"),
    ('dumps 73/0', "b'c__builtin__\\nxrange\\np0\\n(I1\\nI10\\nI2\\ntp1\\nRp2\\n.'"),
    ('loads 73/0', "'range(1, 10, 2)'"),
    ('dumps 73/1', "b'c__builtin__\\nxrange\\nq\\x00(K\\x01K\\nK\\x02tq\\x01Rq\\x02.'"),
    ('loads 73/1', "'range(1, 10, 2)'"),
    ('dumps 73/2', "b'\\x80\\x02c__builtin__\\nxrange\\nq\\x00K\\x01K\\nK\\x02\\x87q\\x01Rq\\x02.'"),
    ('loads 73/2', "'range(1, 10, 2)'"),
    ('dumps 73/3', "b'\\x80\\x03cbuiltins\\nrange\\nq\\x00K\\x01K\\nK\\x02\\x87q\\x01Rq\\x02.'"),
    ('loads 73/3', "'range(1, 10, 2)'"),
    ('dumps 73/4', "b'\\x80\\x04\\x95 \\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x08builtins\\x94\\x8c\\x05range\\x94\\x93\\x94K\\x01K\\nK\\x02\\x87\\x94R\\x94.'"),
    ('loads 73/4', "'range(1, 10, 2)'"),
    ('dumps 73/5', "b'\\x80\\x05\\x95 \\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x08builtins\\x94\\x8c\\x05range\\x94\\x93\\x94K\\x01K\\nK\\x02\\x87\\x94R\\x94.'"),
    ('loads 73/5', "'range(1, 10, 2)'"),
    ('fix_imports 73', "b'\\x80\\x02cbuiltins\\nrange\\nq\\x00K\\x01K\\nK\\x02\\x87q\\x01Rq\\x02.'"),
    ('dumps 74/0', 'sha1:bd9e0ddca9abb9a5897dfae9dc8e941598fff2ea'),
    ('loads 74/0', "'[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 5'"),
    ('dumps 74/1', 'sha1:f71d52e3fa97a46f51b9070cc4def56f102cba44'),
    ('loads 74/1', "'[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 5'"),
    ('dumps 74/2', 'sha1:fab196aa9377689b689ca880deddc07ecc3ae8f8'),
    ('loads 74/2', "'[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 5'"),
    ('dumps 74/3', 'sha1:da510e696f44d91ae439e8f578895a439ddd204a'),
    ('loads 74/3', "'[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 5'"),
    ('dumps 74/4', 'sha1:e48d68ee63fbeb8a3a25e6e41f8564429574537f'),
    ('loads 74/4', "'[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 5'"),
    ('dumps 74/5', 'sha1:6ec8a42d6fd81be3f9f63364bb3c1136d2980ff7'),
    ('loads 74/5', "'[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 5'"),
    ('fix_imports 74', 'sha1:fab196aa9377689b689ca880deddc07ecc3ae8f8'),
    ('dumps 75/0', 'sha1:017bdf99d0d27d349cc6ef4817abc005e8f1fbca'),
    ('loads 75/0', '"{0: \'0\', 1: \'1\', 2: \'2\', 3: \'3\', 4: \'4\', 5: \'5\', 6: \'6\', 7: \'7\', 8: \'8\', 9: \'9\', 10: \'10\', 11: \'11\', 12: \'12\', 13: \'13\', 14: \'14\', 15: \'15\', 16: \'16\', 17: \'17\', 18: \'18\', 19: \'19\', 20: \'20\', 21: \'21\',"'),
    ('dumps 75/1', 'sha1:9e71cb099af64d21acd244a499fe91c5976f9df9'),
    ('loads 75/1', '"{0: \'0\', 1: \'1\', 2: \'2\', 3: \'3\', 4: \'4\', 5: \'5\', 6: \'6\', 7: \'7\', 8: \'8\', 9: \'9\', 10: \'10\', 11: \'11\', 12: \'12\', 13: \'13\', 14: \'14\', 15: \'15\', 16: \'16\', 17: \'17\', 18: \'18\', 19: \'19\', 20: \'20\', 21: \'21\',"'),
    ('dumps 75/2', 'sha1:ebf9f6747fb839e79511703598f1f1c749362947'),
    ('loads 75/2', '"{0: \'0\', 1: \'1\', 2: \'2\', 3: \'3\', 4: \'4\', 5: \'5\', 6: \'6\', 7: \'7\', 8: \'8\', 9: \'9\', 10: \'10\', 11: \'11\', 12: \'12\', 13: \'13\', 14: \'14\', 15: \'15\', 16: \'16\', 17: \'17\', 18: \'18\', 19: \'19\', 20: \'20\', 21: \'21\',"'),
    ('dumps 75/3', 'sha1:cf71ee7d9c2b23d45735d4059c04bcd1bffe0d74'),
    ('loads 75/3', '"{0: \'0\', 1: \'1\', 2: \'2\', 3: \'3\', 4: \'4\', 5: \'5\', 6: \'6\', 7: \'7\', 8: \'8\', 9: \'9\', 10: \'10\', 11: \'11\', 12: \'12\', 13: \'13\', 14: \'14\', 15: \'15\', 16: \'16\', 17: \'17\', 18: \'18\', 19: \'19\', 20: \'20\', 21: \'21\',"'),
    ('dumps 75/4', 'sha1:f929866845050b64c14b3a8e9221bdc539145959'),
    ('loads 75/4', '"{0: \'0\', 1: \'1\', 2: \'2\', 3: \'3\', 4: \'4\', 5: \'5\', 6: \'6\', 7: \'7\', 8: \'8\', 9: \'9\', 10: \'10\', 11: \'11\', 12: \'12\', 13: \'13\', 14: \'14\', 15: \'15\', 16: \'16\', 17: \'17\', 18: \'18\', 19: \'19\', 20: \'20\', 21: \'21\',"'),
    ('dumps 75/5', 'sha1:a0b627806cf61d0960bfba173d2f9641fb8fb18b'),
    ('loads 75/5', '"{0: \'0\', 1: \'1\', 2: \'2\', 3: \'3\', 4: \'4\', 5: \'5\', 6: \'6\', 7: \'7\', 8: \'8\', 9: \'9\', 10: \'10\', 11: \'11\', 12: \'12\', 13: \'13\', 14: \'14\', 15: \'15\', 16: \'16\', 17: \'17\', 18: \'18\', 19: \'19\', 20: \'20\', 21: \'21\',"'),
    ('fix_imports 75', 'sha1:ebf9f6747fb839e79511703598f1f1c749362947'),
    ('dumps 76/0', 'sha1:8271c6cdf9000b601ea4a5b1e9586dbb2de8a812'),
    ('loads 76/0', "'{0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 5'"),
    ('dumps 76/1', 'sha1:2ec1a9f6a9035521a40e968ca7123b0f2ed67a79'),
    ('loads 76/1', "'{0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 5'"),
    ('dumps 76/2', 'sha1:9d306075e39b9e86f42036100fba9c3f8008387d'),
    ('loads 76/2', "'{0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 5'"),
    ('dumps 76/3', 'sha1:d52b503c7a624edb3887c809c260e4cd835baef5'),
    ('loads 76/3', "'{0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 5'"),
    ('dumps 76/4', 'sha1:5f62ecc1b80030a506f164dee191960fb75fabcc'),
    ('loads 76/4', "'{0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 5'"),
    ('dumps 76/5', 'sha1:ab17d8ff274e22c2857df7c6a68abfccc86daa80'),
    ('loads 76/5', "'{0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 5'"),
    ('fix_imports 76', 'sha1:39c5e0b6ee22caf5b2a685fbdcb6073c6646a97e'),
    ('dumps 77/0', 'sha1:d29eed97835960b0bb0e391f087c3c2a798e8fb2'),
    ('loads 77/0', "'frozenset({0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49,'"),
    ('dumps 77/1', 'sha1:0145690ad6d4d4957f9d52dcad662c2da2ac4512'),
    ('loads 77/1', "'frozenset({0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49,'"),
    ('dumps 77/2', 'sha1:dccf9103f2bcb47224267c5a2d48c60c896aeeb5'),
    ('loads 77/2', "'frozenset({0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49,'"),
    ('dumps 77/3', 'sha1:82678b5d54d6e73f1d7e4476c2d7b202bc50e3de'),
    ('loads 77/3', "'frozenset({0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49,'"),
    ('dumps 77/4', 'sha1:532cf5a819f61aeae35603ccd8d72bb320b3217b'),
    ('loads 77/4', "'frozenset({0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49,'"),
    ('dumps 77/5', 'sha1:6592aa4ea18b6b0e2faaac98298bda9cf0610bf6'),
    ('loads 77/5', "'frozenset({0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49,'"),
    ('fix_imports 77', 'sha1:f550ea4d162be4d64df3ce4fc8257eef69a5a6e6'),
    ('dumps 78/0', 'sha1:2aeccbe41888f7d0c89d4ccfa6f4ccf93cb5798b'),
    ('loads 78/0', '"\'yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy"'),
    ('dumps 78/1', 'sha1:e734d2d649dbc8bc6b3e3f28eb398480554aac39'),
    ('loads 78/1', '"\'yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy"'),
    ('dumps 78/2', 'sha1:30f3098fab399f43d11524436df7438a4fab5bb0'),
    ('loads 78/2', '"\'yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy"'),
    ('dumps 78/3', 'sha1:1767f965570cf376d7cedc5da6748be3e7343567'),
    ('loads 78/3', '"\'yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy"'),
    ('dumps 78/4', 'sha1:fce4db4f0384f67759ee1b8d3fbe8fecd2b41816'),
    ('loads 78/4', '"\'yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy"'),
    ('dumps 78/5', 'sha1:12283569105384971cbb5129962233384995637a'),
    ('loads 78/5', '"\'yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy"'),
    ('fix_imports 78', 'sha1:30f3098fab399f43d11524436df7438a4fab5bb0'),
    ('dumps 79/0', 'sha1:b328c298087971e4a2d5d580f43ba82e5d5876fb'),
    ('loads 79/0', '"b\'zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"'),
    ('dumps 79/1', 'sha1:d0f983526977e130a19aa996ed6c01a0bb661820'),
    ('loads 79/1', '"b\'zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"'),
    ('dumps 79/2', 'sha1:bb961b56b32598481e95e58be0b01bba0b3cebcb'),
    ('loads 79/2', '"b\'zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"'),
    ('dumps 79/3', 'sha1:7059354409b778bf748948711e4ebf6c90a40024'),
    ('loads 79/3', '"b\'zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"'),
    ('dumps 79/4', 'sha1:6f9bc81449993fcb00437df1511610f1d246ea95'),
    ('loads 79/4', '"b\'zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"'),
    ('dumps 79/5', 'sha1:24c40071fa269602f3ab6b0dfe28f8ba5a3579ae'),
    ('loads 79/5', '"b\'zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"'),
    ('fix_imports 79', 'sha1:bb961b56b32598481e95e58be0b01bba0b3cebcb'),
    ('dumps 80/0', "b'ccollections\\ndeque\\np0\\n(tRp1\\nI1\\naI2\\na.'"),
    ('loads 80/0', "'deque([1, 2])'"),
    ('dumps 80/1', "b'ccollections\\ndeque\\nq\\x00)Rq\\x01(K\\x01K\\x02e.'"),
    ('loads 80/1', "'deque([1, 2])'"),
    ('dumps 80/2', "b'\\x80\\x02ccollections\\ndeque\\nq\\x00)Rq\\x01(K\\x01K\\x02e.'"),
    ('loads 80/2', "'deque([1, 2])'"),
    ('dumps 80/3', "b'\\x80\\x03ccollections\\ndeque\\nq\\x00)Rq\\x01(K\\x01K\\x02e.'"),
    ('loads 80/3', "'deque([1, 2])'"),
    ('dumps 80/4', 'b\'\\x80\\x04\\x95"\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x0bcollections\\x94\\x8c\\x05deque\\x94\\x93\\x94)R\\x94(K\\x01K\\x02e.\''),
    ('loads 80/4', "'deque([1, 2])'"),
    ('dumps 80/5', 'b\'\\x80\\x05\\x95"\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x0bcollections\\x94\\x8c\\x05deque\\x94\\x93\\x94)R\\x94(K\\x01K\\x02e.\''),
    ('loads 80/5', "'deque([1, 2])'"),
    ('fix_imports 80', "b'\\x80\\x02ccollections\\ndeque\\nq\\x00)Rq\\x01(K\\x01K\\x02e.'"),
    ('dumps 81/0', "b'c__builtin__\\nslice\\np0\\n(I1\\nI2\\nNtp1\\nRp2\\n.'"),
    ('loads 81/0', "'slice(1, 2, None)'"),
    ('dumps 81/1', "b'c__builtin__\\nslice\\nq\\x00(K\\x01K\\x02Ntq\\x01Rq\\x02.'"),
    ('loads 81/1', "'slice(1, 2, None)'"),
    ('dumps 81/2', "b'\\x80\\x02c__builtin__\\nslice\\nq\\x00K\\x01K\\x02N\\x87q\\x01Rq\\x02.'"),
    ('loads 81/2', "'slice(1, 2, None)'"),
    ('dumps 81/3', "b'\\x80\\x03cbuiltins\\nslice\\nq\\x00K\\x01K\\x02N\\x87q\\x01Rq\\x02.'"),
    ('loads 81/3', "'slice(1, 2, None)'"),
    ('dumps 81/4', "b'\\x80\\x04\\x95\\x1f\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x08builtins\\x94\\x8c\\x05slice\\x94\\x93\\x94K\\x01K\\x02N\\x87\\x94R\\x94.'"),
    ('loads 81/4', "'slice(1, 2, None)'"),
    ('dumps 81/5', "b'\\x80\\x05\\x95\\x1f\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x08builtins\\x94\\x8c\\x05slice\\x94\\x93\\x94K\\x01K\\x02N\\x87\\x94R\\x94.'"),
    ('loads 81/5', "'slice(1, 2, None)'"),
    ('fix_imports 81', "b'\\x80\\x02cbuiltins\\nslice\\nq\\x00K\\x01K\\x02N\\x87q\\x01Rq\\x02.'"),
    ('lambda 0', '"PicklingError: Can\'t pickle local object <function <lambda>.<locals>.<lambda> at ADDR>"'),
    ('unpicklable 0', "'TypeError: nope'"),
    ('bad reduce 0', "'PicklingError: __reduce__ must return a string or tuple, not int'"),
    ('short reduce 0', "'PicklingError: tuple returned by __reduce__ must contain 2 through 6 elements'"),
    ('nested 0', "'PicklingError: __reduce__ must return a string or tuple, not int'"),
    ('generator 0', '"TypeError: cannot pickle \'generator\' object"'),
    ('lambda 2', '"PicklingError: Can\'t pickle local object <function <lambda>.<locals>.<lambda> at ADDR>"'),
    ('unpicklable 2', "'TypeError: nope'"),
    ('bad reduce 2', "'PicklingError: __reduce__ must return a string or tuple, not int'"),
    ('short reduce 2', "'PicklingError: tuple returned by __reduce__ must contain 2 through 6 elements'"),
    ('nested 2', "'PicklingError: __reduce__ must return a string or tuple, not int'"),
    ('generator 2', '"TypeError: cannot pickle \'generator\' object"'),
    ('lambda 4', '"PicklingError: Can\'t pickle local object <function <lambda>.<locals>.<lambda> at ADDR>"'),
    ('unpicklable 4', "'TypeError: nope'"),
    ('bad reduce 4', "'PicklingError: __reduce__ must return a string or tuple, not int'"),
    ('short reduce 4', "'PicklingError: tuple returned by __reduce__ must contain 2 through 6 elements'"),
    ('nested 4', "'PicklingError: __reduce__ must return a string or tuple, not int'"),
    ('generator 4', '"TypeError: cannot pickle \'generator\' object"'),
    ('lambda 5', '"PicklingError: Can\'t pickle local object <function <lambda>.<locals>.<lambda> at ADDR>"'),
    ('unpicklable 5', "'TypeError: nope'"),
    ('bad reduce 5', "'PicklingError: __reduce__ must return a string or tuple, not int'"),
    ('short reduce 5', "'PicklingError: tuple returned by __reduce__ must contain 2 through 6 elements'"),
    ('nested 5', "'PicklingError: __reduce__ must return a string or tuple, not int'"),
    ('generator 5', '"TypeError: cannot pickle \'generator\' object"'),
    ('notes', '(\'PicklingError\', \'__reduce__ must return a string or tuple, not int\', [\'when serializing BadReduce object\', \'when serializing tuple item 0\', "when serializing dict item \'k\'", \'when serializing list item 0\'])'),
    ('notes2', '(\'PicklingError\', "Can\'t pickle local object <function <lambda>.<locals>.<lambda>.<locals>.<lambda> at ADDR>", [\'when serializing list item 0\', "when serializing dict item \'a\'"])'),
    ('proto big', "'ValueError: pickle protocol must be <= 5'"),
    ('proto -1', "b'\\x80\\x05K\\x01.'"),
    ('proto -2', "b'\\x80\\x05K\\x01.'"),
    ('proto str', '"TypeError: \'str\' object cannot be interpreted as an integer"'),
    ('dumps args', "'TypeError: dumps() takes at most 2 positional arguments (3 given)'"),
    ('dumps none', '"TypeError: dumps() missing required argument \'obj\' (pos 1)"'),
    ('Pickler none', '"TypeError: Pickler() missing required argument \'file\' (pos 1)"'),
    ('Pickler file', '"TypeError: file must have a \'write\' attribute"'),
    ('loads none', "'TypeError: loads() takes exactly 1 positional argument (0 given)'"),
    ('loads str', '"TypeError: a bytes-like object is required, not \'str\'"'),
    ('buffer callback proto', "'ValueError: buffer_callback needs protocol >= 5'"),
    ('bad 0', "'EOFError: Ran out of input'"),
    ('bad enc 0', "'EOFError: Ran out of input'"),
    ('bad bytes 0', "'EOFError: Ran out of input'"),
    ('bad 1', "'UnpicklingError: pickle data was truncated'"),
    ('bad enc 1', "'UnpicklingError: pickle data was truncated'"),
    ('bad bytes 1', "'UnpicklingError: pickle data was truncated'"),
    ('bad 2', "'ValueError: unsupported pickle protocol: 6'"),
    ('bad enc 2', "'ValueError: unsupported pickle protocol: 6'"),
    ('bad bytes 2', "'ValueError: unsupported pickle protocol: 6'"),
    ('bad 3', "'EOFError: Ran out of input'"),
    ('bad enc 3', "'EOFError: Ran out of input'"),
    ('bad bytes 3', "'EOFError: Ran out of input'"),
    ('bad 4', "'UnpicklingError: unexpected MARK found'"),
    ('bad enc 4', "'UnpicklingError: unexpected MARK found'"),
    ('bad bytes 4', "'UnpicklingError: unexpected MARK found'"),
    ('bad 5', "'UnpicklingError: unpickling stack underflow'"),
    ('bad enc 5', "'UnpicklingError: unpickling stack underflow'"),
    ('bad bytes 5', "'UnpicklingError: unpickling stack underflow'"),
    ('bad 6', "'UnpicklingError: unpickling stack underflow'"),
    ('bad enc 6', "'UnpicklingError: unpickling stack underflow'"),
    ('bad bytes 6', "'UnpicklingError: unpickling stack underflow'"),
    ('bad 7', "'UnpicklingError: unpickling stack underflow'"),
    ('bad enc 7', "'UnpicklingError: unpickling stack underflow'"),
    ('bad bytes 7', "'UnpicklingError: unpickling stack underflow'"),
    ('bad 8', '"UnpicklingError: invalid load key, \'z\'."'),
    ('bad enc 8', '"UnpicklingError: invalid load key, \'z\'."'),
    ('bad bytes 8', '"UnpicklingError: invalid load key, \'z\'."'),
    ('bad 9', '"UnpicklingError: invalid load key, \'\\\\xff\'."'),
    ('bad enc 9', '"UnpicklingError: invalid load key, \'\\\\xff\'."'),
    ('bad bytes 9', '"UnpicklingError: invalid load key, \'\\\\xff\'."'),
    ('bad 10', '"UnpicklingError: invalid load key, \'\\\\x27\'."'),
    ('bad enc 10', '"UnpicklingError: invalid load key, \'\\\\x27\'."'),
    ('bad bytes 10', '"UnpicklingError: invalid load key, \'\\\\x27\'."'),
    ('bad 11', "'UnpicklingError: Memo value not found at index 5'"),
    ('bad enc 11', "'UnpicklingError: Memo value not found at index 5'"),
    ('bad bytes 11', "'UnpicklingError: Memo value not found at index 5'"),
    ('bad 12', "'UnpicklingError: Memo value not found at index 7'"),
    ('bad enc 12', "'UnpicklingError: Memo value not found at index 7'"),
    ('bad bytes 12', "'UnpicklingError: Memo value not found at index 7'"),
    ('bad 13', "'ValueError: could not convert string to int'"),
    ('bad enc 13', "'ValueError: could not convert string to int'"),
    ('bad bytes 13', "'ValueError: could not convert string to int'"),
    ('bad 14', "'UnpicklingError: the STRING opcode argument must be quoted'"),
    ('bad enc 14', "'UnpicklingError: the STRING opcode argument must be quoted'"),
    ('bad bytes 14', "'UnpicklingError: the STRING opcode argument must be quoted'"),
    ('bad 15', "'UnpicklingError: the STRING opcode argument must be quoted'"),
    ('bad enc 15', "'UnpicklingError: the STRING opcode argument must be quoted'"),
    ('bad bytes 15', "'UnpicklingError: the STRING opcode argument must be quoted'"),
    ('bad 16', "'UnpicklingError: pickle data was truncated'"),
    ('bad enc 16', "'UnpicklingError: pickle data was truncated'"),
    ('bad bytes 16', "'UnpicklingError: pickle data was truncated'"),
    ('bad 17', "'UnpicklingError: odd number of items for DICT'"),
    ('bad enc 17', "'UnpicklingError: odd number of items for DICT'"),
    ('bad bytes 17', "'UnpicklingError: odd number of items for DICT'"),
    ('bad 18', "'UnpicklingError: could not find MARK'"),
    ('bad enc 18', "'UnpicklingError: could not find MARK'"),
    ('bad bytes 18', "'UnpicklingError: could not find MARK'"),
    ('bad 19', '"AttributeError: module \'builtins\' has no attribute \'nope\'"'),
    ('bad enc 19', '"AttributeError: module \'builtins\' has no attribute \'nope\'"'),
    ('bad bytes 19', '"AttributeError: module \'builtins\' has no attribute \'nope\'"'),
    ('bad 20', '"ModuleNotFoundError: No module named \'os.\'; \'os\' is not a package"'),
    ('bad enc 20', '"ModuleNotFoundError: No module named \'os.\'; \'os\' is not a package"'),
    ('bad bytes 20', '"ModuleNotFoundError: No module named \'os.\'; \'os\' is not a package"'),
    ('bad 21', '"ModuleNotFoundError: No module named \'x\'"'),
    ('bad enc 21', '"ModuleNotFoundError: No module named \'x\'"'),
    ('bad bytes 21', '"ModuleNotFoundError: No module named \'x\'"'),
    ('bad 22', "'UnpicklingError: unpickling stack underflow'"),
    ('bad enc 22', "'UnpicklingError: unpickling stack underflow'"),
    ('bad bytes 22', "'UnpicklingError: unpickling stack underflow'"),
    ('bad 23', "'UnpicklingError: A load persistent id instruction was encountered, but no persistent_load function was specified.'"),
    ('bad enc 23', "'UnpicklingError: A load persistent id instruction was encountered, but no persistent_load function was specified.'"),
    ('bad bytes 23', "'UnpicklingError: A load persistent id instruction was encountered, but no persistent_load function was specified.'"),
    ('bad 24', "'ValueError: unregistered extension code 1'"),
    ('bad enc 24', "'ValueError: unregistered extension code 1'"),
    ('bad bytes 24', "'ValueError: unregistered extension code 1'"),
    ('bad 25', "'UnpicklingError: pickle stream refers to out-of-band data but no *buffers* argument was given'"),
    ('bad enc 25', "'UnpicklingError: pickle stream refers to out-of-band data but no *buffers* argument was given'"),
    ('bad bytes 25', "'UnpicklingError: pickle stream refers to out-of-band data but no *buffers* argument was given'"),
    ('bad 26', '"TypeError: memoryview: a bytes-like object is required, not \'int\'"'),
    ('bad enc 26', '"TypeError: memoryview: a bytes-like object is required, not \'int\'"'),
    ('bad bytes 26', '"TypeError: memoryview: a bytes-like object is required, not \'int\'"'),
    ('bad 27', "'UnpicklingError: pickle data was truncated'"),
    ('bad enc 27', "'UnpicklingError: pickle data was truncated'"),
    ('bad bytes 27', "'UnpicklingError: pickle data was truncated'"),
    ('bad 28', "'UnpicklingError: NEWOBJ class argument must be a type, not int'"),
    ('bad enc 28', "'UnpicklingError: NEWOBJ class argument must be a type, not int'"),
    ('bad bytes 28', "'UnpicklingError: NEWOBJ class argument must be a type, not int'"),
    ('bad 29', "'UnpicklingError: NEWOBJ class argument must be a type, not int'"),
    ('bad enc 29', "'UnpicklingError: NEWOBJ class argument must be a type, not int'"),
    ('bad bytes 29', "'UnpicklingError: NEWOBJ class argument must be a type, not int'"),
    ('bad 30', "'UnpicklingError: NEWOBJ args argument must be a tuple, not int'"),
    ('bad enc 30', "'UnpicklingError: NEWOBJ args argument must be a tuple, not int'"),
    ('bad bytes 30', "'UnpicklingError: NEWOBJ args argument must be a tuple, not int'"),
    ('bad 31', "'1'"),
    ('bad enc 31', "'1'"),
    ('bad bytes 31', "'1'"),
    ('bad 32', "'0'"),
    ('bad enc 32', "'0'"),
    ('bad bytes 32', "'0'"),
    ('bad 33', "'False'"),
    ('bad enc 33', "'False'"),
    ('bad bytes 33', "'False'"),
    ('bad 34', "'-5'"),
    ('bad enc 34', "'-5'"),
    ('bad bytes 34', "'-5'"),
    ('bad 35', "'12'"),
    ('bad enc 35', "'12'"),
    ('bad bytes 35', "'12'"),
    ('bad 36', "'1.5'"),
    ('bad enc 36', "'1.5'"),
    ('bad bytes 36', "'1.5'"),
    ('bad 37', "'ValueError: could not convert string to float'"),
    ('bad enc 37', "'ValueError: could not convert string to float'"),
    ('bad bytes 37', "'ValueError: could not convert string to float'"),
    ('bad 38', '"\'ab\'"'),
    ('bad enc 38', '"\'ab\'"'),
    ('bad bytes 38', '"b\'ab\'"'),
    ('bad 39', '"\'€\'"'),
    ('bad enc 39', '"\'€\'"'),
    ('bad bytes 39', '"\'€\'"'),
    ('bad 40', "'[1]'"),
    ('bad enc 40', "'[1]'"),
    ('bad bytes 40', "'[1]'"),
    ('bad 41', "'[1, 2]'"),
    ('bad enc 41', "'[1, 2]'"),
    ('bad bytes 41', "'[1, 2]'"),
    ('bad 42', "'{1: 2}'"),
    ('bad enc 42', "'{1: 2}'"),
    ('bad bytes 42', "'{1: 2}'"),
    ('bad 43', "'(1, 2)'"),
    ('bad enc 43', "'(1, 2)'"),
    ('bad bytes 43', "'(1, 2)'"),
    ('bad 44', "'{1}'"),
    ('bad enc 44', "'{1}'"),
    ('bad bytes 44', "'{1}'"),
    ('bad 45', "'frozenset({1})'"),
    ('bad enc 45', "'frozenset({1})'"),
    ('bad bytes 45', "'frozenset({1})'"),
    ('bad 46', "'2'"),
    ('bad enc 46', "'2'"),
    ('bad bytes 46', "'2'"),
    ('bad 47', "'UnpicklingError: unpickling stack underflow'"),
    ('bad enc 47', "'UnpicklingError: unpickling stack underflow'"),
    ('bad bytes 47', "'UnpicklingError: unpickling stack underflow'"),
    ('bad 48', "'(1, 1)'"),
    ('bad enc 48', "'(1, 1)'"),
    ('bad bytes 48', "'(1, 1)'"),
    ('bad 49', "'1'"),
    ('bad enc 49', "'1'"),
    ('bad bytes 49', "'1'"),
    ('bad 50', "'1'"),
    ('bad enc 50', "'1'"),
    ('bad bytes 50', "'1'"),
    ('bad 51', "'32767'"),
    ('bad enc 51', "'32767'"),
    ('bad bytes 51', "'32767'"),
    ('bad 52', "'UnpicklingError: LONG pickle has negative byte count'"),
    ('bad enc 52', "'UnpicklingError: LONG pickle has negative byte count'"),
    ('bad bytes 52', "'UnpicklingError: LONG pickle has negative byte count'"),
    ('bad 53', '"<class \'range\'>"'),
    ('bad enc 53', '"<class \'range\'>"'),
    ('bad bytes 53', '"<class \'range\'>"'),
    ('bad 54', '"<class \'collections.UserDict\'>"'),
    ('bad enc 54', '"<class \'collections.UserDict\'>"'),
    ('bad bytes 54', '"<class \'collections.UserDict\'>"'),
    ('bad 55', '"<class \'Exception\'>"'),
    ('bad enc 55', '"<class \'Exception\'>"'),
    ('bad bytes 55', '"<class \'Exception\'>"'),
    ('bad 56', '"\'abc\'"'),
    ('bad enc 56', '"\'abc\'"'),
    ('bad bytes 56', '"b\'abc\'"'),
    ('bad 57', '"\'hi\'"'),
    ('bad enc 57', '"\'hi\'"'),
    ('bad bytes 57', '"b\'hi\'"'),
    ('bad 58', '"b\'hi\'"'),
    ('bad enc 58', '"b\'hi\'"'),
    ('bad bytes 58', '"b\'hi\'"'),
    ('bad 59', '"bytearray(b\'hi\')"'),
    ('bad enc 59', '"bytearray(b\'hi\')"'),
    ('bad bytes 59', '"bytearray(b\'hi\')"'),
    ('bad 60', "'<pkmod.Plain object at ADDR>'"),
    ('bad enc 60', "'<pkmod.Plain object at ADDR>'"),
    ('bad bytes 60', "'<pkmod.Plain object at ADDR>'"),
    ('bad 61', "'<pkmod.Plain object at ADDR>'"),
    ('bad enc 61', "'<pkmod.Plain object at ADDR>'"),
    ('bad bytes 61', "'<pkmod.Plain object at ADDR>'"),
    ('bad 62', '"AttributeError: module \'pkmod\' has no attribute \'Outer.Inner\'"'),
    ('bad enc 62', '"AttributeError: module \'pkmod\' has no attribute \'Outer.Inner\'"'),
    ('bad bytes 62', '"AttributeError: module \'pkmod\' has no attribute \'Outer.Inner\'"'),
    ('bad 63', '"<class \'pkmod.Outer.Inner\'>"'),
    ('bad enc 63', '"<class \'pkmod.Outer.Inner\'>"'),
    ('bad bytes 63', '"<class \'pkmod.Outer.Inner\'>"'),
    ('bad 64', '"AttributeError: Can\'t resolve path \'Outer.Nope.\' on module \'pkmod\'"'),
    ('bad enc 64', '"AttributeError: Can\'t resolve path \'Outer.Nope.\' on module \'pkmod\'"'),
    ('bad bytes 64', '"AttributeError: Can\'t resolve path \'Outer.Nope.\' on module \'pkmod\'"'),
    ('bad 65', "'UnpicklingError: state is not a dictionary'"),
    ('bad enc 65', "'UnpicklingError: state is not a dictionary'"),
    ('bad bytes 65', "'UnpicklingError: state is not a dictionary'"),
    ('bad 66', "'(None, {})'"),
    ('bad enc 66', "'(None, {})'"),
    ('bad bytes 66', "'(None, {})'"),
    ('bad 67', "'UnpicklingError: state is not a dictionary'"),
    ('bad enc 67', "'UnpicklingError: state is not a dictionary'"),
    ('bad bytes 67', "'UnpicklingError: state is not a dictionary'"),
    ('bad 68', "'UnpicklingError: state is not a dictionary'"),
    ('bad enc 68', "'UnpicklingError: state is not a dictionary'"),
    ('bad bytes 68', "'UnpicklingError: state is not a dictionary'"),
    ('bad 69', "'UnpicklingError: could not find MARK'"),
    ('bad enc 69', "'UnpicklingError: could not find MARK'"),
    ('bad bytes 69', "'UnpicklingError: could not find MARK'"),
    ('bad 70', "'UnpicklingError: could not find MARK'"),
    ('bad enc 70', "'UnpicklingError: could not find MARK'"),
    ('bad bytes 70', "'UnpicklingError: could not find MARK'"),
    ('bad 71', "'UnpicklingError: unpickling stack underflow'"),
    ('bad enc 71', "'UnpicklingError: unpickling stack underflow'"),
    ('bad bytes 71', "'UnpicklingError: unpickling stack underflow'"),
    ('bad 72', "'UnpicklingError: odd number of items for SETITEMS'"),
    ('bad enc 72', "'UnpicklingError: odd number of items for SETITEMS'"),
    ('bad bytes 72', "'UnpicklingError: odd number of items for SETITEMS'"),
    ('bad 73', "'UnpicklingError: odd number of items for SETITEMS'"),
    ('bad enc 73', "'UnpicklingError: odd number of items for SETITEMS'"),
    ('bad bytes 73', "'UnpicklingError: odd number of items for SETITEMS'"),
    ('bad 74', '"TypeError: \'NoneType\' object does not support item assignment"'),
    ('bad enc 74', '"TypeError: \'NoneType\' object does not support item assignment"'),
    ('bad bytes 74', '"TypeError: \'NoneType\' object does not support item assignment"'),
    ('bad 75', '"AttributeError: \'NoneType\' object has no attribute \'add\'"'),
    ('bad enc 75', '"AttributeError: \'NoneType\' object has no attribute \'add\'"'),
    ('bad bytes 75', '"AttributeError: \'NoneType\' object has no attribute \'add\'"'),
    ('py2 str', "'éab'"),
    ('py2 str ascii', '"UnicodeDecodeError: \'ascii\' codec can\'t decode byte 0xe9 in position 0: ordinal not in range(128)"'),
    ('py2 str errors', "'�ab'"),
    ('loads kw', '1'),
    ('loads extra', '1'),
    ('loads memoryview', '5'),
    ('loads bytearray', '5'),
    ('persistent 0', "(b'(lp0\\nPone\\naVplain\\np1\\na(Ptwo\\ntp2\\na.', [('loaded', 'one'), 'plain', (('loaded', 'two'),)])"),
    ('no persistent_load 0', "'UnpicklingError: A load persistent id instruction was encountered, but no persistent_load function was specified.'"),
    ('persistent 1', "(b']q\\x00(X\\x03\\x00\\x00\\x00oneq\\x01QX\\x05\\x00\\x00\\x00plainq\\x02(X\\x03\\x00\\x00\\x00twoq\\x03Qtq\\x04e.', [('loaded', 'one'), 'plain', (('loaded', 'two'),)])"),
    ('no persistent_load 1', "'UnpicklingError: A load persistent id instruction was encountered, but no persistent_load function was specified.'"),
    ('persistent 2', "(b'\\x80\\x02]q\\x00(X\\x03\\x00\\x00\\x00oneq\\x01QX\\x05\\x00\\x00\\x00plainq\\x02X\\x03\\x00\\x00\\x00twoq\\x03Q\\x85q\\x04e.', [('loaded', 'one'), 'plain', (('loaded', 'two'),)])"),
    ('no persistent_load 2', "'UnpicklingError: A load persistent id instruction was encountered, but no persistent_load function was specified.'"),
    ('persistent 3', "(b'\\x80\\x03]q\\x00(X\\x03\\x00\\x00\\x00oneq\\x01QX\\x05\\x00\\x00\\x00plainq\\x02X\\x03\\x00\\x00\\x00twoq\\x03Q\\x85q\\x04e.', [('loaded', 'one'), 'plain', (('loaded', 'two'),)])"),
    ('no persistent_load 3', "'UnpicklingError: A load persistent id instruction was encountered, but no persistent_load function was specified.'"),
    ('persistent 4', "(b'\\x80\\x04\\x95\\x1d\\x00\\x00\\x00\\x00\\x00\\x00\\x00]\\x94(\\x8c\\x03one\\x94Q\\x8c\\x05plain\\x94\\x8c\\x03two\\x94Q\\x85\\x94e.', [('loaded', 'one'), 'plain', (('loaded', 'two'),)])"),
    ('no persistent_load 4', "'UnpicklingError: A load persistent id instruction was encountered, but no persistent_load function was specified.'"),
    ('persistent 5', "(b'\\x80\\x05\\x95\\x1d\\x00\\x00\\x00\\x00\\x00\\x00\\x00]\\x94(\\x8c\\x03one\\x94Q\\x8c\\x05plain\\x94\\x8c\\x03two\\x94Q\\x85\\x94e.', [('loaded', 'one'), 'plain', (('loaded', 'two'),)])"),
    ('no persistent_load 5', "'UnpicklingError: A load persistent id instruction was encountered, but no persistent_load function was specified.'"),
    ('attr hooks', "(b'\\x80\\x02]q\\x00(X\\x01\\x00\\x00\\x00Xq\\x01QK\\x08e.', ['XX', 8])"),
    ('dispatch_table', "(b'\\x80\\x03]q\\x00cbuiltins\\ncomplex\\nq\\x01G@\\x00\\x00\\x00\\x00\\x00\\x00\\x00G?\\xf0\\x00\\x00\\x00\\x00\\x00\\x00\\x86q\\x02Rq\\x03a.', [(2+1j)])"),
    ('class dispatch_table', "(b'\\x80\\x04\\x95\\x19\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x8c\\x05pkmod\\x94\\x8c\\x05Plain\\x94\\x93\\x94K\\x1e\\x85\\x94R\\x94.', 30)"),
    ('reducer_override', '"TypeError: cannot pickle \'module\' object"'),
    ('find_class', "'UnpicklingError: forbidden pkmod.Plain'"),
    ('find_class direct', "'join'"),
    ('find_class dotted', '"AttributeError: module \'pkmod\' has no attribute \'Outer.Inner\'"'),
    ('multi', "(b'\\x80\\x02]q\\x00K\\x01a.\\x80\\x02X\\x01\\x00\\x00\\x00aq\\x01.\\x80\\x02]q\\x02K\\x01a.\\x80\\x02]q\\x00(K\\x01K\\x02e.\\x80\\x02h\\x00.', [[1], 'a', [1], [1, 2], [1, 2], 'Ran out of input'])"),
    ('memo proxy', "([(0, '[1, 2]')], 0, b'\\x80\\x02]q\\x00(K\\x01K\\x02e.\\x80\\x02h\\t.', 'PicklerMemoProxy', <class 'dict'>)"),
    ('unpickler memo', "'UnpicklingError: Memo value not found at index 5'"),
    ('memo bad', '"TypeError: \'memo\' attribute must be a PicklerMemoProxy object or dict, not int"'),
    ('unpickler memo bad', '"TypeError: \'memo\' attribute must be an UnpicklerMemoProxy object or dict, not int"'),
    ('unpickler memo key', "'TypeError: memo key must be integers'"),
    ('unpickler memo neg', "'ValueError: memo key must be positive integers.'"),
    ('memo del', "'TypeError: attribute deletion is not supported'"),
    ('fast', "(b'\\x80\\x02](](K\\x01K\\x02e](K\\x01K\\x02ee.', 1, 1)"),
    ('fast recursive', '"ValueError: fast mode: can\'t pickle cyclic objects including object type list at ADDR"'),
    ('bin', '0'),
    ('dispatch_table missing', '"AttributeError: \'_pickle.Pickler\' object has no attribute \'dispatch_table\'"'),
    ('Unpickler file', '"TypeError: file must have \'read\' and \'readline\' attributes"'),
    ('Unpickler none', '"TypeError: Unpickler() missing required argument \'file\' (pos 1)"'),
    ('unpickler no init', "'UnpicklingError: Unpickler.__init__() was not called by NoInit.__init__()'"),
    ('pickler no init', "'PicklingError: Pickler.__init__() was not called by NoInitP.__init__()'"),
    ('reader 0', 'sha1:84f9740a0826107628d04811315c7c688da368fc'),
    ('reader 1', 'sha1:21ea3035a1f33d994ab863a09867a9f5cb8f0131'),
    ('reader 2', 'sha1:5433fc9586a72b70ac2fb6b344c6d4b8152d11bc'),
    ('reader 3', 'sha1:f39761b526a90d0a5d0cdfbf93d441e155320e4c'),
    ('reader 4', "([1, 'abc', b'xxxxxxxxxx', 2.5, (1,)], [('read', 1), ('read', 1), ('read', 1), ('read', 8), ('read', 39)])"),
    ('reader 5', "([1, 'abc', b'xxxxxxxxxx', 2.5, (1,)], [('read', 1), ('read', 1), ('read', 1), ('read', 8), ('read', 39)])"),
    ('peeker', "(['a', 'a', 'a'], 2, [('peek', 131072), ('read', 24), ('read', 5)])"),
    ('bad read', '"TypeError: a bytes-like object is required, not \'str\'"'),
    ('truncated file', "'UnpicklingError: pickle data was truncated'"),
    ('empty file', "'EOFError: Ran out of input'"),
    ('writer small', "[b'\\x80\\x04\\x95\\t\\x00\\x00\\x00\\x00\\x00\\x00\\x00]\\x94(K\\x01K\\x02e.']"),
    ('writer big', '[10, 100000, 6, 70000, 65547, 24280]'),
    ('writer proto 2', '[89810]'),
    ('dump no write', '"TypeError: file must have a \'write\' attribute"'),
    ('oob bytes 0', "'ValueError: buffer_callback needs protocol >= 5'"),
    ('oob bytes 2', "'ValueError: buffer_callback needs protocol >= 5'"),
    ('oob bytes 5', "(b'\\x80\\x05\\x95\\r\\x00\\x00\\x00\\x00\\x00\\x00\\x00]\\x94(\\x97\\x98C\\x03abc\\x94e.', 1, ['PickleBuffer', 'bytes'], [b'abc', b'abc'])"),
    ('oob bytearray 0', "'ValueError: buffer_callback needs protocol >= 5'"),
    ('oob bytearray 2', "'ValueError: buffer_callback needs protocol >= 5'"),
    ('oob bytearray 5', "(b'\\x80\\x05\\x95\\x13\\x00\\x00\\x00\\x00\\x00\\x00\\x00]\\x94(\\x97\\x96\\x03\\x00\\x00\\x00\\x00\\x00\\x00\\x00abc\\x94e.', 1, ['PickleBuffer', 'bytearray'], [b'abc', b'abc'])"),
    ('inband 0', "'PicklingError: PickleBuffer can only be pickled with protocol >= 5'"),
    ('inband bytes 0', "'PicklingError: PickleBuffer can only be pickled with protocol >= 5'"),
    ('inband 1', "'PicklingError: PickleBuffer can only be pickled with protocol >= 5'"),
    ('inband bytes 1', "'PicklingError: PickleBuffer can only be pickled with protocol >= 5'"),
    ('inband 2', "'PicklingError: PickleBuffer can only be pickled with protocol >= 5'"),
    ('inband bytes 2', "'PicklingError: PickleBuffer can only be pickled with protocol >= 5'"),
    ('inband 3', "'PicklingError: PickleBuffer can only be pickled with protocol >= 5'"),
    ('inband bytes 3', "'PicklingError: PickleBuffer can only be pickled with protocol >= 5'"),
    ('inband 4', "'PicklingError: PickleBuffer can only be pickled with protocol >= 5'"),
    ('inband bytes 4', "'PicklingError: PickleBuffer can only be pickled with protocol >= 5'"),
    ('inband 5', "b'\\x80\\x05\\x95\\r\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x96\\x02\\x00\\x00\\x00\\x00\\x00\\x00\\x00xy\\x94.'"),
    ('inband bytes 5', "b'\\x80\\x05\\x95\\x06\\x00\\x00\\x00\\x00\\x00\\x00\\x00C\\x02xy\\x94.'"),
    ('false callback', "'UnpicklingError: pickle stream refers to out-of-band data but no *buffers* argument was given'"),
    ('missing buffers', "'UnpicklingError: pickle stream refers to out-of-band data but no *buffers* argument was given'"),
    ('few buffers', "'UnpicklingError: not enough out-of-band buffers'"),
    ('readonly buffer', 'True'),
    ('writable buffer', "bytearray(b'a')"),
    ('picklebuffer api', "('B', 5, (False, 5, b'hello'), 'operation forbidden on released PickleBuffer object', 'pickle', 'Wrapper for potentially out-of-band buffers')"),
    ('picklebuffer str', '"TypeError: a bytes-like object is required, not \'str\'"'),
    ('picklebuffer subclass', '"TypeError: type \'pickle.PickleBuffer\' is not an acceptable base type"'),
    ('picklebuffer noncontig', "'BufferError: cannot extract raw buffer from non-contiguous buffer'"),
    ('noncontig dumps', "'PicklingError: PickleBuffer can not be pickled when pointing to a non-contiguous buffer'"),
    ('extension', 'sha1:a69f6f2c7973555e4b761a983901a19b60be9862'),
    ('unregistered ext', "'ValueError: unregistered extension code 7'"),
    ('names', "['PickleBuffer', 'PickleError', 'Pickler', 'PicklingError', 'Unpickler', 'UnpicklingError', 'dump', 'dumps', 'load', 'loads']"),
    ('exceptions', "[('_pickle', 'PickleError', 'Exception'), ('_pickle', 'PicklingError', 'PickleError'), ('_pickle', 'UnpicklingError', 'PickleError')]"),
    ('types', "[('_pickle', 'Pickler'), ('_pickle', 'Unpickler')]"),
    ('pickler doc', "'This takes a binary file for writing a pickle data stream.\\n\\n'"),
    ('dumps doc', "'Return the pickled representation of the object as a bytes object.\\n\\nThe optional'"),
    ('text sig', '(\'($module, /, obj, protocol=None, *, fix_imports=True,\\n      buffer_callback=None)\', "($module, data, /, *, fix_imports=True, encoding=\'ASCII\',\\n      errors=\'strict\', buffers=())")'),
    ('module funcs', '[True, True]'),
    ('copy', '(True, [{1: (2, [3])}, [2]])'),
    ('kw protocol', "b'I1\\n.'"),
    ('fix_imports kw', "b'\\x80\\x02cUserDict\\nIterableUserDict\\nq\\x00.'"),
    ('sizeof', "'int'"),
    ('pickler subclass attrs', '(None, 0)'),
]

mismatches = [(label, actual, expected) for (label, actual), (_, expected) in zip(ACTUAL, EXPECTED)
              if actual != expected]
assert len(ACTUAL) == len(EXPECTED), (len(ACTUAL), len(EXPECTED))
for mismatch in mismatches[:20]:
    print(mismatch)
assert not mismatches, '%d mismatches, first: %r' % (len(mismatches), mismatches[0])
"#;

const STRESS: &str = r"
import _pickle
def build(depth):
    if depth == 0:
        return [depth, 'leaf', b'x', (depth,), {'k': depth}]
    return {'n': [build(depth - 1) for _ in range(3)], 's': {depth, -depth}, 't': (1.5, None)}
tree = build(4)
for proto in range(6):
    data = _pickle.dumps(tree, proto)
    assert _pickle.loads(data) == tree, proto
pair = _pickle.loads(_pickle.dumps([tree, tree], 4))
assert pair[0] is pair[1] and pair[1] == tree
";
