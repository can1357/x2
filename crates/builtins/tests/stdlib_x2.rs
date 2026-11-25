//! The native `_x2` introspection module: disassembly of every object kind `dis.dis`
//! accepts, code tables, live sets and the counters.
//!
//! Budget: one Match-driver interpreter, no GC stress, no stdlib imports.

mod support;

use objects::{Gc, dict, intern};
use vm::{Driver, call, function};

#[test]
fn x2_module_disassembles_and_reports_code_tables_live_sets_and_counters() {
    let mut interp = support::start(support::config(Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let source = r#"import _x2
def f(n):
    t = 0
    for i in range(n):
        t = t + i * 2
    return t

class W:
    def __init__(self):
        self.parts = []
    def write(self, s):
        self.parts.append(s)

def tiny(a):
    return a

w = W()
_x2.dis(tiny, file=w)
assert ''.join(w.parts) == (
    'code tiny name=tiny file=<x2 test> line=14\n'
    '  flags=OPTIMIZED|NEWLOCALS argcount=1 posonly=0 kwonly=0 nlocals=1 framesize=1\n'
    '  slots: r0 a\n'
    '  sites: attr ; global ; call ; item 0; iter \n'
    "  names: 'a'\n"
    '  positions: 0:14:14:0:0, 1:15:15:4:12\n'
    '  code:\n'
    '      0    14  ENTER\n'
    '      1    15  RETURN r0\n'
), ''.join(w.parts)

# The loop function: assert structure, not instruction positions (code shapes change).
w = W()
_x2.dis(f, file=w)
text = ''.join(w.parts)
lines = text.splitlines()
assert lines[0] == 'code f name=f file=<x2 test> line=2', text
assert lines[1].startswith('  flags=OPTIMIZED|NEWLOCALS argcount=1 posonly=0 kwonly=0 nlocals=3 '), text
assert '  slots: r0 n, r1 t, r2 i' in lines and '    K0 = 2' in lines, text
assert '  sites: attr ; global range; call C0; item 0; iter T0 for' in lines, text
code_lines = lines[lines.index('  code:') + 1:-1]
ops = [line.split()[2] for line in code_lines]
assert ops[0] == 'ENTER' and ops[-1] == 'RETURN', ops
for op in ['LOAD_GLOBAL', 'CALL', 'GET_ITER', 'ITER_NEXT', 'ADDVV']:
    assert op in ops, (op, ops)
pcs = [int(line.split()[0]) for line in code_lines]
assert pcs == sorted(pcs) and pcs[0] == 0, pcs
assert lines[-1].startswith('  loops: '), text
loop_pcs = tuple(int(pc) for pc in lines[-1][len('  loops: '):].split(', '))
assert all(pc in pcs for pc in loop_pcs), (loop_pcs, pcs)
assert ' | ' not in text

f(3)
w = W()
_x2.dis(f, file=w, adaptive=True)
adaptive = ''.join(w.parts).splitlines()
global_line = next(line for line in adaptive if ' LOAD_GLOBAL ' in line)
canonical, _, quickened = global_line.partition('  | ')
assert canonical.endswith('@range') and quickened.startswith('LOAD_GLOBAL'), global_line
state = quickened.split()[1]
assert state in ('specialised', 'disabled', 'warming'), global_line
assert ' misses=' in quickened and ' respecs=' in quickened, global_line

info = _x2.code_info(f)
assert info['name'] == 'f' and info['qualname'] == 'f'
assert (info['argcount'], info['posonlyargcount'], info['kwonlyargcount']) == (1, 0, 0)
assert info['nlocals'] == 3 and info['framesize'] >= 4, info
assert info['words'] == len(info['live_tops']) and info['words'] > pcs[-1], info
assert info['slots'] == ('n', 't', 'i')
assert info['constants'] == ('2',)
assert 'range' in info['names'], info['names']
assert info['loops'] == loop_pcs, (info['loops'], loop_pcs)
assert info['exceptions'] == []
assert min(info['live_tops']) >= 3 and max(info['live_tops']) <= info['framesize']

live = _x2.live_sets(f.__code__)
assert sorted(live['rows']) == pcs, (sorted(live['rows']), pcs)
assert sorted(live['loops']) == sorted(loop_pcs), live['loops']
for row in live['rows'].values():
    assert row[:3] == (0, 1, 2) and all(reg < info['framesize'] for reg in row), row
for pc in loop_pcs:
    header = live['loops'][pc]
    assert header == live['rows'][pc] and len(header) == 4, header
assert live['rows'][pcs[-1]] == (0, 1, 2)
assert _x2.live_sets(f) == live

class C:
    def m(self):
        return 1
w = W()
_x2.dis(C, file=w)
assert ''.join(w.parts).startswith('Disassembly of m:\ncode C.m name=m '), w.parts
w = W()
_x2.dis(C().m, file=w)
assert ''.join(w.parts).startswith('code C.m name=m ')

def g():
    yield 1
w = W()
_x2.dis(g(), file=w)
assert ''.join(w.parts).startswith('code g name=g ')

try:
    _x2.dis(1)
except TypeError as error:
    assert str(error) == "don't know how to disassemble int objects", error
else:
    raise AssertionError('dis(1) did not raise')
try:
    _x2.dis(f, w)
except TypeError as error:
    assert str(error) == 'dis() takes 1 positional argument but 2 were given', error
else:
    raise AssertionError('positional file accepted')
try:
    _x2.code_info(1)
except TypeError as error:
    assert str(error) == "code_info() expected a code object or a function, not 'int'", error
else:
    raise AssertionError('code_info(1) did not raise')

stats = _x2.gc_stats()
assert stats['minor'] >= 0 and stats['bytes_allocated'] > 0
assert isinstance(stats['pause_histogram'], list) and stats['pause_histogram']
assert _x2.cache_stats() == {'enabled': False}
"#;
    let unit = support::compile(vm, source, "<x2 test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<dict::Dict>::exact(globals).expect("dict");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("key");
    let name = intern::intern_static(&mut vm.rt, "__main__").expect("name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("module name");
    let builtins = vm.builtins();
    let function = function::new(vm, code, globals, builtins).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}
