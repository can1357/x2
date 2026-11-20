//! CPython 3.15.2 opcode snapshots and a focused native GC-rooting smoke test.
//!
//! Design counts: one Match driver; seven non-stress interpreters retain stdlib
//! imports, all opcode flags, 17,136 stack-effect cases and argument errors. One
//! additional stress interpreter imports only `_opcode` and makes ten native calls;
//! no driver matrix.

mod support;

use objects::dict::{self, Dict};
use objects::{Gc, intern};
use vm::{VmThread, call, function};

fn interpreter() -> Box<vm::Interpreter> {
    interpreter_with_config(support::config(vm::Driver::Match, false, false))
}

fn interpreter_with_config(config: vm::VmConfig) -> Box<vm::Interpreter> {
    let mut interp = support::start(config);
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    interp
}

fn run(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "/opcode-tests.py");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let namespace = dict::new(&mut vm.rt).expect("namespace");
    let globals = Gc::<Dict>::exact(namespace).expect("dict");
    let name = vm.rt.name(objects::Name::DunderName);
    let main = intern::intern_static(&mut vm.rt, "__main__").expect("main name");
    dict::setitem(&mut vm.rt, globals, name, main).expect("module name");
    let function = function::new(vm, code, namespace, vm.builtins()).expect("function");
    call::run_with_locals(vm, function, namespace)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn native_description_results_survive_gc_stress() {
    let mut interp = interpreter_with_config(support::config(vm::Driver::Match, false, true));
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import _opcode as opcode
class Index:
    def __init__(self, value):
        self.value = value
    def __index__(self):
        return self.value
names = opcode.get_special_method_names()
for iteration in range(3):
    operations = opcode.get_nb_ops()
    intrinsics = opcode.get_intrinsic1_descs()
    assert operations[0] == ('NB_ADD', '+')
    assert intrinsics[-1] == 'INTRINSIC_TYPEALIAS'
    assert opcode.stack_effect(Index(46), Index(3)) == -2
    operations.clear()
assert names == ['__enter__', '__exit__', '__aenter__', '__aexit__']
",
    );
}

#[test]
fn dis_views_x2_code_in_cpython_opnames() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import dis, io
assert dis.COMPILER_FLAG_NAMES[1] == 'OPTIMIZED'
assert dis.opname[dis.opmap['LOAD_CONST']] == 'LOAD_CONST'
def function(x):
    return x + 1
first = function.__code__.co_firstlineno
ins = list(dis.get_instructions(function))
assert all(i.opcode == dis.opmap[i.opname] for i in ins), ins
assert ins[0].opname == 'RESUME' and ins[1].positions.lineno == first + 1, ins
assert ('BINARY_OP', '+') in [(i.opname, i.argrepr) for i in ins], ins
assert ins[-1].opname == 'RETURN_VALUE', ins
assert [i.offset for i in ins] == sorted({i.offset for i in ins})
out = io.StringIO()
dis.dis(function, file=out)
assert 'RESUME' in out.getvalue() and '(+)' in out.getvalue(), out.getvalue()
assert dis.Bytecode(function).dis() == out.getvalue()
assert [i.opname for i in dis.Bytecode(function)] == [i.opname for i in ins]
assert [i.line_number for i in dis.get_instructions(function, first_line=100)][1] == 101
def outer(a):
    def inner():
        return a
    return inner
out = io.StringIO()
dis.dis(outer, file=out)
assert '\nDisassembly of <code object inner' in out.getvalue(), out.getvalue()
assert [i.opname for i in dis.get_instructions(outer)][:2] == ['MAKE_CELL', 'RESUME']
assert ('LOAD_DEREF', 'a') in [(i.opname, i.argval) for i in dis.get_instructions(outer(1))]
assert outer.__code__._varname_from_oparg(0) == 'a'
def loop(n):
    total = 0
    for i in range(n):
        if i % 2:
            total += i
    return total
co = loop.__code__
ins = list(dis.get_instructions(loop))
labels = {i.offset: i.label for i in ins if i.label is not None}
jumps = [i for i in ins if i.opcode in dis.hasjump]
assert jumps and all(j.argval in labels and j.jump_target == j.argval for j in jumps), jumps
assert all(j.argrepr == f'to L{labels[j.argval]}' for j in jumps)
assert set(dis.findlabels(co.co_code)) == {j.argval for j in jumps}
assert ('LOAD_GLOBAL', 'range') in [(i.opname, i.argval) for i in ins]
lines = list(co.co_lines())
assert lines[-1][1] == 2 * len(list(co.co_positions())), lines
first = co.co_firstlineno
assert set(range(first, first + 6)) <= {line for _, line in dis.findlinestarts(co)}
module = compile('import os\nfrom . import x\nlazy import foo\nglobal g\ng = 1\n', 'm', 'exec')
assert list(dis._find_imports(module)) == [('os', 0, None), ('', 1, ('x',)), ('foo', 0, None)]
assert list(dis._find_store_names(module)) == ['os', 'x', 'foo', 'g']
out = io.StringIO()
dis.dis(module, file=out)
assert 'IMPORT_NAME' in out.getvalue() and '(foo + lazy)' in out.getvalue(), out.getvalue()
",
    );
}

#[test]
fn executor_facility_is_explicitly_unavailable() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import _opcode
code = (lambda: None).__code__
for offset in [-1, 0, 1, 1000000]:
    try:
        _opcode.get_executor(code=code, offset=offset)
    except RuntimeError as error:
        assert str(error) == 'Executors are not available in this build'
    else:
        raise AssertionError('x2 must not fabricate CPython executor objects')
",
    );
}

#[test]
fn index_protocol_conversion_order_and_description_mutability() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
import _opcode as o
class Index:
    def __init__(self, value):
        self.value = value
    def __index__(self):
        return self.value
assert o.is_valid(Index(82)) is True
assert o.has_arg(opcode=Index(82)) is True
assert o.stack_effect(Index(46), Index(3)) == -2
assert o.stack_effect(46, 1 << 32) == 1
assert o.stack_effect(46, (1 << 32) + 3) == -2
assert o.stack_effect(False) == 0
assert o.is_valid(True) is True
class Broken:
    def __index__(self):
        raise LookupError('index called')
for call in [lambda: o.is_valid(Broken()), lambda: o.stack_effect(Broken(), 0, jump=1), lambda: o.stack_effect(1, Broken(), jump=1), lambda: o.get_executor(object(), Broken())]:
    try:
        call()
    except LookupError as error:
        assert str(error) == 'index called'
    else:
        raise AssertionError('conversion exceptions must propagate before implementation checks')
class OnlyInt:
    def __int__(self):
        return 1
try:
    o.stack_effect(1, OnlyInt())
except TypeError as error:
    assert str(error) == "'OnlyInt' object cannot be interpreted as an integer"
else:
    raise AssertionError('__int__ is not the index protocol')
for function in [o.get_intrinsic1_descs, o.get_intrinsic2_descs, o.get_special_method_names, o.get_nb_ops]:
    first = function()
    second = function()
    assert first == second and first is not second
    first.clear()
    assert function() == second
assert o.get_specialization_stats() is None
for name, expected in [('x' * 120, 'x' * 100), ('é' * 70, 'é' * 50), ('a' * 99 + 'é' * 10, 'a' * 99)]:
    cls = type(name, (), {})
    try:
        o.get_executor(cls(), 0)
    except TypeError as error:
        assert str(error) == "expected a code object, not '" + expected + "'"
    else:
        raise AssertionError('get_executor must validate code type')
"#,
    );
}

#[test]
fn real_opcode_and_dis_imports_and_oracle_surface() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import _opcode as o
import opcode
import dis
assert sorted(vars(o)) == ['ENABLE_SPECIALIZATION', '__doc__', '__loader__', '__name__', '__package__', '__spec__', 'get_executor', 'get_intrinsic1_descs', 'get_intrinsic2_descs', 'get_nb_ops', 'get_special_method_names', 'get_specialization_stats', 'has_arg', 'has_const', 'has_exc', 'has_free', 'has_jump', 'has_local', 'has_name', 'is_valid', 'stack_effect']
assert o.__doc__ == 'Opcode support module.'
assert o.ENABLE_SPECIALIZATION == 1
assert not hasattr(o, 'ENABLE_SPECIALIZATION_FT')
assert o.get_intrinsic1_descs() == ['INTRINSIC_1_INVALID', 'INTRINSIC_PRINT', 'INTRINSIC_IMPORT_STAR', 'INTRINSIC_STOPITERATION_ERROR', 'INTRINSIC_ASYNC_GEN_WRAP', 'INTRINSIC_UNARY_POSITIVE', 'INTRINSIC_LIST_TO_TUPLE', 'INTRINSIC_TYPEVAR', 'INTRINSIC_PARAMSPEC', 'INTRINSIC_TYPEVARTUPLE', 'INTRINSIC_SUBSCRIPT_GENERIC', 'INTRINSIC_TYPEALIAS']
assert o.get_intrinsic2_descs() == ['INTRINSIC_2_INVALID', 'INTRINSIC_PREP_RERAISE_STAR', 'INTRINSIC_TYPEVAR_WITH_BOUND', 'INTRINSIC_TYPEVAR_WITH_CONSTRAINTS', 'INTRINSIC_SET_FUNCTION_TYPE_PARAMS', 'INTRINSIC_SET_TYPEPARAM_DEFAULT']
assert o.get_special_method_names() == ['__enter__', '__exit__', '__aenter__', '__aexit__']
assert o.get_nb_ops() == [('NB_ADD', '+'), ('NB_AND', '&'), ('NB_FLOOR_DIVIDE', '//'), ('NB_LSHIFT', '<<'), ('NB_MATRIX_MULTIPLY', '@'), ('NB_MULTIPLY', '*'), ('NB_REMAINDER', '%'), ('NB_OR', '|'), ('NB_POWER', '**'), ('NB_RSHIFT', '>>'), ('NB_SUBTRACT', '-'), ('NB_TRUE_DIVIDE', '/'), ('NB_XOR', '^'), ('NB_INPLACE_ADD', '+='), ('NB_INPLACE_AND', '&='), ('NB_INPLACE_FLOOR_DIVIDE', '//='), ('NB_INPLACE_LSHIFT', '<<='), ('NB_INPLACE_MATRIX_MULTIPLY', '@='), ('NB_INPLACE_MULTIPLY', '*='), ('NB_INPLACE_REMAINDER', '%='), ('NB_INPLACE_OR', '|='), ('NB_INPLACE_POWER', '**='), ('NB_INPLACE_RSHIFT', '>>='), ('NB_INPLACE_SUBTRACT', '-='), ('NB_INPLACE_TRUE_DIVIDE', '/='), ('NB_INPLACE_XOR', '^='), ('NB_SUBSCR', '[]')]
assert opcode._common_constants == [AssertionError, NotImplementedError, tuple, all, any, list, set, None, '', True, False, -1]
assert dis.COMPILER_FLAG_NAMES[128] == 'COROUTINE'
assert opcode.HAVE_ARGUMENT == 41
assert opcode.hasarg == [128, 254, 255, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 69, 70, 71, 72, 73, 74, 75, 76, 77, 78, 79, 80, 81, 82, 83, 84, 85, 86, 87, 88, 89, 90, 91, 92, 93, 94, 95, 96, 97, 98, 99, 100, 101, 102, 103, 104, 105, 106, 107, 108, 109, 110, 111, 112, 113, 114, 115, 116, 117, 118, 119, 236, 238, 240, 241, 242, 243, 244, 246, 247, 248, 249, 250, 252, 257, 258, 259, 260, 261, 263, 264, 265, 266]
assert opcode.hasconst == [81]
assert opcode.hasname == [59, 62, 63, 71, 72, 79, 90, 91, 92, 95, 109, 114, 115, 248]
assert opcode.hasjump == [66, 68, 74, 75, 76, 99, 100, 101, 102, 105, 236, 247, 257, 258, 259, 260]
assert opcode.hasfree == [60, 89, 96, 110]
assert opcode.haslocal == [61, 82, 83, 84, 85, 86, 87, 88, 111, 112, 113, 261, 266]
assert opcode.hasexc == [263, 264, 265]
raw = b'\x80\x00Q\x00!\x00'
assert [(i.opname, i.opcode, i.arg, i.argval) for i in dis._get_instructions_bytes(raw, original_code=raw)] == [('RESUME', 128, 0, 0), ('RETURN_VALUE', 33, None, None)]

",
    );
}

#[test]
fn all_real_pseudo_specialized_and_invalid_opcode_flags() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
import _opcode as o
expected = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 69, 70, 71, 72, 73, 74, 75, 76, 77, 78, 79, 80, 81, 82, 83, 84, 85, 86, 87, 88, 89, 90, 91, 92, 93, 94, 95, 96, 97, 98, 99, 100, 101, 102, 103, 104, 105, 106, 107, 108, 109, 110, 111, 112, 113, 114, 115, 116, 117, 118, 119, 128, 129, 130, 131, 132, 133, 134, 135, 136, 137, 138, 139, 140, 141, 142, 143, 144, 145, 146, 147, 148, 149, 150, 151, 152, 153, 154, 155, 156, 157, 158, 159, 160, 161, 162, 163, 164, 165, 166, 167, 168, 169, 170, 171, 172, 173, 174, 175, 176, 177, 178, 179, 180, 181, 182, 183, 184, 185, 186, 187, 188, 189, 190, 191, 192, 193, 194, 195, 196, 197, 198, 199, 200, 201, 202, 203, 204, 205, 206, 207, 208, 209, 210, 211, 212, 213, 214, 215, 216, 217, 218, 233, 234, 235, 236, 237, 238, 239, 240, 241, 242, 243, 244, 245, 246, 247, 248, 249, 250, 251, 252, 253, 254, 255, 256, 257, 258, 259, 260, 261, 262, 263, 264, 265, 266]
for opcode in range(-2, 270):
    assert o.is_valid(opcode) is (opcode in expected), ("is_valid", opcode)
expected = [42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 69, 70, 71, 72, 73, 74, 75, 76, 77, 78, 79, 80, 81, 82, 83, 84, 85, 86, 87, 88, 89, 90, 91, 92, 93, 94, 95, 96, 97, 98, 99, 100, 101, 102, 103, 104, 105, 106, 107, 108, 109, 110, 111, 112, 113, 114, 115, 116, 117, 118, 119, 128, 144, 145, 146, 147, 148, 149, 150, 152, 154, 155, 156, 158, 159, 160, 161, 162, 163, 164, 165, 166, 167, 168, 169, 170, 171, 172, 173, 174, 175, 176, 177, 178, 181, 182, 183, 184, 185, 186, 187, 188, 189, 190, 191, 192, 193, 194, 195, 196, 197, 198, 199, 201, 202, 203, 204, 207, 216, 217, 218, 236, 238, 240, 241, 242, 243, 244, 246, 247, 248, 249, 250, 252, 254, 255, 257, 258, 259, 260, 261, 263, 264, 265, 266]
for opcode in range(-2, 270):
    assert o.has_arg(opcode) is (opcode in expected), ("has_arg", opcode)
expected = [81]
for opcode in range(-2, 270):
    assert o.has_const(opcode) is (opcode in expected), ("has_const", opcode)
expected = [59, 62, 63, 71, 72, 79, 90, 91, 92, 95, 109, 114, 115, 185, 195, 198, 199, 207, 248]
for opcode in range(-2, 270):
    assert o.has_name(opcode) is (opcode in expected), ("has_name", opcode)
expected = [66, 68, 74, 75, 76, 99, 100, 101, 102, 105, 175, 176, 177, 178, 181, 182, 202, 204, 236, 247, 257, 258, 259, 260]
for opcode in range(-2, 270):
    assert o.has_jump(opcode) is (opcode in expected), ("has_jump", opcode)
expected = [60, 89, 96, 110]
for opcode in range(-2, 270):
    assert o.has_free(opcode) is (opcode in expected), ("has_free", opcode)
expected = [3, 61, 82, 83, 84, 85, 86, 87, 88, 111, 112, 113, 261, 266]
for opcode in range(-2, 270):
    assert o.has_local(opcode) is (opcode in expected), ("has_local", opcode)
expected = [263, 264, 265]
for opcode in range(-2, 270):
    assert o.has_exc(opcode) is (opcode in expected), ("has_exc", opcode)
for opcode in [-2147483648, 2147483647]:
    assert o.is_valid(opcode) is False
    assert o.has_arg(opcode) is False

"#,
    );
}

#[test]
fn oracle_stack_effect_matrix_including_c_int_wraparound_and_jumps() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
import _opcode as o
arguments = [None, -2147483648, -4, -3, -2, -1, 0, 1, 2, 3, 255, 256, 511, 65535, 2147483646, 2147483647, 2147483648, 4294967295, 4294967296, 1099511627776, 9223372036854775807]
groups = [
    ([-2, -1, 3, 120, 121, 122, 123, 124, 125, 126, 127, 129, 130, 131, 132, 133, 134, 135, 136, 137, 138, 139, 140, 141, 142, 143, 144, 145, 146, 147, 148, 149, 150, 151, 152, 153, 154, 155, 156, 157, 158, 159, 160, 161, 162, 163, 164, 165, 166, 167, 168, 169, 170, 171, 172, 173, 174, 175, 176, 177, 178, 179, 180, 181, 182, 183, 184, 185, 186, 187, 188, 189, 190, 191, 192, 193, 194, 195, 196, 197, 198, 199, 200, 201, 202, 203, 204, 205, 206, 207, 208, 209, 210, 211, 212, 213, 214, 215, 216, 217, 218, 219, 220, 221, 222, 223, 224, 225, 226, 227, 228, 229, 230, 231, 232, 267, 268, 269], ((None, None, None), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (None, None, None))),
    ([0, 5, 6, 12, 14, 17, 21, 25, 26, 33, 34, 37, 38, 39, 40, 51, 56, 58, 60, 61, 62, 63, 67, 69, 74, 75, 76, 89, 90, 96, 105, 112, 119, 128, 237, 238, 239, 244, 245, 246, 252, 253, 254, 255, 256, 257, 258, 259, 260, 262], ((0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0))),
    ([1, 8, 10, 28, 66, 98, 109, 113, 234, 235, 247], ((-2, -2, -2), (-2, -2, -2), (-2, -2, -2), (-2, -2, -2), (-2, -2, -2), (-2, -2, -2), (-2, -2, -2), (-2, -2, -2), (-2, -2, -2), (-2, -2, -2), (-2, -2, -2), (-2, -2, -2), (-2, -2, -2), (-2, -2, -2), (-2, -2, -2), (-2, -2, -2), (-2, -2, -2), (-2, -2, -2), (-2, -2, -2), (-2, -2, -2), (-2, -2, -2))),
    ([2, 7, 9, 11, 13, 18, 27, 29, 42, 52, 54, 55, 59, 72, 73, 99, 100, 101, 102, 107, 110, 111, 114, 115, 233, 240, 241, 242, 243, 266], ((-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1))),
    ([4, 36, 251], ((-3, -3, -3), (-3, -3, -3), (-3, -3, -3), (-3, -3, -3), (-3, -3, -3), (-3, -3, -3), (-3, -3, -3), (-3, -3, -3), (-3, -3, -3), (-3, -3, -3), (-3, -3, -3), (-3, -3, -3), (-3, -3, -3), (-3, -3, -3), (-3, -3, -3), (-3, -3, -3), (-3, -3, -3), (-3, -3, -3), (-3, -3, -3), (-3, -3, -3), (-3, -3, -3))),
    ([15, 16, 19, 20, 22, 23, 24, 30, 31, 32, 41, 68, 70, 71, 80, 81, 82, 83, 84, 85, 87, 92, 93, 94, 236, 261], ((1, 1, 1), (1, 1, 1), (1, 1, 1), (1, 1, 1), (1, 1, 1), (1, 1, 1), (1, 1, 1), (1, 1, 1), (1, 1, 1), (1, 1, 1), (1, 1, 1), (1, 1, 1), (1, 1, 1), (1, 1, 1), (1, 1, 1), (1, 1, 1), (1, 1, 1), (1, 1, 1), (1, 1, 1), (1, 1, 1), (1, 1, 1))),
    ([35], ((-4, -4, -4), (-4, -4, -4), (-4, -4, -4), (-4, -4, -4), (-4, -4, -4), (-4, -4, -4), (-4, -4, -4), (-4, -4, -4), (-4, -4, -4), (-4, -4, -4), (-4, -4, -4), (-4, -4, -4), (-4, -4, -4), (-4, -4, -4), (-4, -4, -4), (-4, -4, -4), (-4, -4, -4), (-4, -4, -4), (-4, -4, -4), (-4, -4, -4), (-4, -4, -4))),
    ([43], ((-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-2, -2, -2), (-1, -1, -1), (-2, -2, -2), (-1, -1, -1), (-2, -2, -2), (-1, -1, -1), (-2, -2, -2), (-2, -2, -2), (-1, -1, -1), (-2, -2, -2), (-2, -2, -2), (-1, -1, -1), (-2, -2, -2), (-1, -1, -1), (-2, -2, -2), (-1, -1, -1), (-1, -1, -1), (-2, -2, -2))),
    ([44, 46, 47, 48, 49], ((1, 1, 1), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (1, 1, 1), (0, 0, 0), (-1, -1, -1), (-2, -2, -2), (-254, -254, -254), (-255, -255, -255), (-510, -510, -510), (-65534, -65534, -65534), (-2147483645, -2147483645, -2147483645), (-2147483646, -2147483646, -2147483646), (None, None, None), (None, None, None), (1, 1, 1), (1, 1, 1), (None, None, None))),
    ([45], ((1, 1, 1), (1, 1, 1), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (1, 1, 1), (-1, -1, -1), (-3, -3, -3), (-5, -5, -5), (-509, -509, -509), (-511, -511, -511), (-1021, -1021, -1021), (-131069, -131069, -131069), (None, None, None), (None, None, None), (1, 1, 1), (None, None, None), (1, 1, 1), (1, 1, 1), (None, None, None))),
    ([50, 249], ((-1, -1, -1), (None, None, None), (None, None, None), (None, None, None), (1, 1, 1), (0, 0, 0), (-1, -1, -1), (-2, -2, -2), (-3, -3, -3), (-4, -4, -4), (-256, -256, -256), (-257, -257, -257), (-512, -512, -512), (-65536, -65536, -65536), (None, None, None), (None, None, None), (None, None, None), (0, 0, 0), (-1, -1, -1), (-1, -1, -1), (0, 0, 0))),
    ([53, 250], ((-2, -2, -2), (None, None, None), (None, None, None), (1, 1, 1), (0, 0, 0), (-1, -1, -1), (-2, -2, -2), (-3, -3, -3), (-4, -4, -4), (-5, -5, -5), (-257, -257, -257), (-258, -258, -258), (-513, -513, -513), (-65537, -65537, -65537), (None, None, None), (None, None, None), (None, None, None), (-1, -1, -1), (-2, -2, -2), (-2, -2, -2), (-1, -1, -1))),
    ([57], ((1, 1, 1), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (1, 1, 1), (1, 1, 1), (1, 1, 1), (1, 1, 1), (1, 1, 1), (1, 1, 1), (1, 1, 1), (1, 1, 1), (1, 1, 1), (None, None, None), (None, None, None), (None, None, None), (1, 1, 1), (1, 1, 1), (None, None, None))),
    ([64], ((-1, -1, -1), (None, None, None), (None, None, None), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (None, None, None), (None, None, None), (None, None, None), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1))),
    ([65, 77, 78, 104, 106, 108], ((-1, -1, -1), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (-1, -1, -1), (None, None, None), (None, None, None), (None, None, None), (-1, -1, -1), (-1, -1, -1), (None, None, None))),
    ([79], ((0, 0, 0), (0, 0, 0), (0, 0, 0), (1, 1, 1), (0, 0, 0), (1, 1, 1), (0, 0, 0), (1, 1, 1), (0, 0, 0), (1, 1, 1), (1, 1, 1), (0, 0, 0), (1, 1, 1), (1, 1, 1), (0, 0, 0), (1, 1, 1), (0, 0, 0), (1, 1, 1), (0, 0, 0), (0, 0, 0), (1, 1, 1))),
    ([86, 88], ((2, 2, 2), (2, 2, 2), (2, 2, 2), (2, 2, 2), (2, 2, 2), (2, 2, 2), (2, 2, 2), (2, 2, 2), (2, 2, 2), (2, 2, 2), (2, 2, 2), (2, 2, 2), (2, 2, 2), (2, 2, 2), (2, 2, 2), (2, 2, 2), (2, 2, 2), (2, 2, 2), (2, 2, 2), (2, 2, 2), (2, 2, 2))),
    ([91], ((1, 1, 1), (1, 1, 1), (1, 1, 1), (2, 2, 2), (1, 1, 1), (2, 2, 2), (1, 1, 1), (2, 2, 2), (1, 1, 1), (2, 2, 2), (2, 2, 2), (1, 1, 1), (2, 2, 2), (2, 2, 2), (1, 1, 1), (2, 2, 2), (1, 1, 1), (2, 2, 2), (1, 1, 1), (1, 1, 1), (2, 2, 2))),
    ([95, 248], ((-2, -2, -2), (-2, -2, -2), (-2, -2, -2), (-1, -1, -1), (-2, -2, -2), (-1, -1, -1), (-2, -2, -2), (-1, -1, -1), (-2, -2, -2), (-1, -1, -1), (-1, -1, -1), (-2, -2, -2), (-1, -1, -1), (-1, -1, -1), (-2, -2, -2), (-1, -1, -1), (-2, -2, -2), (-1, -1, -1), (-2, -2, -2), (-2, -2, -2), (-1, -1, -1))),
    ([97], ((-2, -2, -2), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (-2, -2, -2), (-2, -2, -2), (-2, -2, -2), (-2, -2, -2), (-2, -2, -2), (-2, -2, -2), (-2, -2, -2), (-2, -2, -2), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (-2, -2, -2), (-2, -2, -2), (None, None, None))),
    ([103], ((0, 0, 0), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (0, 0, 0), (-1, -1, -1), (-2, -2, -2), (-3, -3, -3), (-255, -255, -255), (-256, -256, -256), (-511, -511, -511), (-65535, -65535, -65535), (-2147483646, -2147483646, -2147483646), (-2147483647, -2147483647, -2147483647), (None, None, None), (None, None, None), (0, 0, 0), (0, 0, 0), (None, None, None))),
    ([116], ((0, 0, 0), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0), (None, None, None), (None, None, None), (0, 0, 0), (0, 0, 0), (None, None, None))),
    ([117], ((0, 0, 0), (None, None, None), (251, 251, 251), (252, 252, 252), (253, 253, 253), (254, 254, 254), (0, 0, 0), (1, 1, 1), (2, 2, 2), (3, 3, 3), (255, 255, 255), (1, 1, 1), (256, 256, 256), (510, 510, 510), (8388861, 8388861, 8388861), (8388862, 8388862, 8388862), (None, None, None), (254, 254, 254), (0, 0, 0), (0, 0, 0), (254, 254, 254))),
    ([118], ((-1, -1, -1), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (None, None, None), (-1, -1, -1), (0, 0, 0), (1, 1, 1), (2, 2, 2), (254, 254, 254), (255, 255, 255), (510, 510, 510), (65534, 65534, 65534), (2147483645, 2147483645, 2147483645), (2147483646, 2147483646, 2147483646), (None, None, None), (None, None, None), (-1, -1, -1), (-1, -1, -1), (None, None, None))),
    ([263], ((2, 0, 2), (2, 0, 2), (2, 0, 2), (2, 0, 2), (2, 0, 2), (2, 0, 2), (2, 0, 2), (2, 0, 2), (2, 0, 2), (2, 0, 2), (2, 0, 2), (2, 0, 2), (2, 0, 2), (2, 0, 2), (2, 0, 2), (2, 0, 2), (2, 0, 2), (2, 0, 2), (2, 0, 2), (2, 0, 2), (2, 0, 2))),
    ([264, 265], ((1, 0, 1), (1, 0, 1), (1, 0, 1), (1, 0, 1), (1, 0, 1), (1, 0, 1), (1, 0, 1), (1, 0, 1), (1, 0, 1), (1, 0, 1), (1, 0, 1), (1, 0, 1), (1, 0, 1), (1, 0, 1), (1, 0, 1), (1, 0, 1), (1, 0, 1), (1, 0, 1), (1, 0, 1), (1, 0, 1), (1, 0, 1))),
]
for opcodes, effects in groups:
    for opcode in opcodes:
        for argument, expected_jumps in zip(arguments, effects):
            for jump, expected in zip([None, False, True], expected_jumps):
                if expected is None:
                    try:
                        o.stack_effect(opcode, argument, jump=jump)
                    except ValueError as error:
                        assert str(error) == "invalid opcode or oparg"
                    else:
                        raise AssertionError((opcode, argument, jump))
                else:
                    assert o.stack_effect(opcode, argument, jump=jump) == expected, (opcode, argument, jump)

"#,
    );
}

#[test]
fn oracle_argument_errors_and_precedence() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
import _opcode as o
cases = [
    (lambda: o.is_valid(), TypeError, "is_valid() missing required argument 'opcode' (pos 1)"),
    (lambda: o.is_valid(1, 2), TypeError, 'is_valid() takes at most 1 argument (2 given)'),
    (lambda: o.is_valid(1, x=2), TypeError, 'is_valid() takes at most 1 argument (2 given)'),
    (lambda: o.is_valid(x=2), TypeError, "is_valid() missing required argument 'opcode' (pos 1)"),
    (lambda: o.is_valid('1'), TypeError, "'str' object cannot be interpreted as an integer"),
    (lambda: o.is_valid(1.5), TypeError, "'float' object cannot be interpreted as an integer"),
    (lambda: o.is_valid(None), TypeError, "'NoneType' object cannot be interpreted as an integer"),
    (lambda: o.is_valid(1 << 100), OverflowError, 'Python int too large to convert to C int'),
    (lambda: o.is_valid(-(1 << 100)), OverflowError, 'Python int too large to convert to C int'),
    (lambda: o.has_arg(), TypeError, "has_arg() missing required argument 'opcode' (pos 1)"),
    (lambda: o.has_arg(1, 2), TypeError, 'has_arg() takes at most 1 argument (2 given)'),
    (lambda: o.has_arg(1, x=2), TypeError, 'has_arg() takes at most 1 argument (2 given)'),
    (lambda: o.has_arg(x=2), TypeError, "has_arg() missing required argument 'opcode' (pos 1)"),
    (lambda: o.has_arg('1'), TypeError, "'str' object cannot be interpreted as an integer"),
    (lambda: o.has_arg(1.5), TypeError, "'float' object cannot be interpreted as an integer"),
    (lambda: o.has_arg(None), TypeError, "'NoneType' object cannot be interpreted as an integer"),
    (lambda: o.has_arg(1 << 100), OverflowError, 'Python int too large to convert to C int'),
    (lambda: o.has_arg(-(1 << 100)), OverflowError, 'Python int too large to convert to C int'),
    (lambda: o.has_const(), TypeError, "has_const() missing required argument 'opcode' (pos 1)"),
    (lambda: o.has_const(1, 2), TypeError, 'has_const() takes at most 1 argument (2 given)'),
    (lambda: o.has_const(1, x=2), TypeError, 'has_const() takes at most 1 argument (2 given)'),
    (lambda: o.has_const(x=2), TypeError, "has_const() missing required argument 'opcode' (pos 1)"),
    (lambda: o.has_const('1'), TypeError, "'str' object cannot be interpreted as an integer"),
    (lambda: o.has_const(1.5), TypeError, "'float' object cannot be interpreted as an integer"),
    (lambda: o.has_const(None), TypeError, "'NoneType' object cannot be interpreted as an integer"),
    (lambda: o.has_const(1 << 100), OverflowError, 'Python int too large to convert to C int'),
    (lambda: o.has_const(-(1 << 100)), OverflowError, 'Python int too large to convert to C int'),
    (lambda: o.has_name(), TypeError, "has_name() missing required argument 'opcode' (pos 1)"),
    (lambda: o.has_name(1, 2), TypeError, 'has_name() takes at most 1 argument (2 given)'),
    (lambda: o.has_name(1, x=2), TypeError, 'has_name() takes at most 1 argument (2 given)'),
    (lambda: o.has_name(x=2), TypeError, "has_name() missing required argument 'opcode' (pos 1)"),
    (lambda: o.has_name('1'), TypeError, "'str' object cannot be interpreted as an integer"),
    (lambda: o.has_name(1.5), TypeError, "'float' object cannot be interpreted as an integer"),
    (lambda: o.has_name(None), TypeError, "'NoneType' object cannot be interpreted as an integer"),
    (lambda: o.has_name(1 << 100), OverflowError, 'Python int too large to convert to C int'),
    (lambda: o.has_name(-(1 << 100)), OverflowError, 'Python int too large to convert to C int'),
    (lambda: o.has_jump(), TypeError, "has_jump() missing required argument 'opcode' (pos 1)"),
    (lambda: o.has_jump(1, 2), TypeError, 'has_jump() takes at most 1 argument (2 given)'),
    (lambda: o.has_jump(1, x=2), TypeError, 'has_jump() takes at most 1 argument (2 given)'),
    (lambda: o.has_jump(x=2), TypeError, "has_jump() missing required argument 'opcode' (pos 1)"),
    (lambda: o.has_jump('1'), TypeError, "'str' object cannot be interpreted as an integer"),
    (lambda: o.has_jump(1.5), TypeError, "'float' object cannot be interpreted as an integer"),
    (lambda: o.has_jump(None), TypeError, "'NoneType' object cannot be interpreted as an integer"),
    (lambda: o.has_jump(1 << 100), OverflowError, 'Python int too large to convert to C int'),
    (lambda: o.has_jump(-(1 << 100)), OverflowError, 'Python int too large to convert to C int'),
    (lambda: o.has_free(), TypeError, "has_free() missing required argument 'opcode' (pos 1)"),
    (lambda: o.has_free(1, 2), TypeError, 'has_free() takes at most 1 argument (2 given)'),
    (lambda: o.has_free(1, x=2), TypeError, 'has_free() takes at most 1 argument (2 given)'),
    (lambda: o.has_free(x=2), TypeError, "has_free() missing required argument 'opcode' (pos 1)"),
    (lambda: o.has_free('1'), TypeError, "'str' object cannot be interpreted as an integer"),
    (lambda: o.has_free(1.5), TypeError, "'float' object cannot be interpreted as an integer"),
    (lambda: o.has_free(None), TypeError, "'NoneType' object cannot be interpreted as an integer"),
    (lambda: o.has_free(1 << 100), OverflowError, 'Python int too large to convert to C int'),
    (lambda: o.has_free(-(1 << 100)), OverflowError, 'Python int too large to convert to C int'),
    (lambda: o.has_local(), TypeError, "has_local() missing required argument 'opcode' (pos 1)"),
    (lambda: o.has_local(1, 2), TypeError, 'has_local() takes at most 1 argument (2 given)'),
    (lambda: o.has_local(1, x=2), TypeError, 'has_local() takes at most 1 argument (2 given)'),
    (lambda: o.has_local(x=2), TypeError, "has_local() missing required argument 'opcode' (pos 1)"),
    (lambda: o.has_local('1'), TypeError, "'str' object cannot be interpreted as an integer"),
    (lambda: o.has_local(1.5), TypeError, "'float' object cannot be interpreted as an integer"),
    (lambda: o.has_local(None), TypeError, "'NoneType' object cannot be interpreted as an integer"),
    (lambda: o.has_local(1 << 100), OverflowError, 'Python int too large to convert to C int'),
    (lambda: o.has_local(-(1 << 100)), OverflowError, 'Python int too large to convert to C int'),
    (lambda: o.has_exc(), TypeError, "has_exc() missing required argument 'opcode' (pos 1)"),
    (lambda: o.has_exc(1, 2), TypeError, 'has_exc() takes at most 1 argument (2 given)'),
    (lambda: o.has_exc(1, x=2), TypeError, 'has_exc() takes at most 1 argument (2 given)'),
    (lambda: o.has_exc(x=2), TypeError, "has_exc() missing required argument 'opcode' (pos 1)"),
    (lambda: o.has_exc('1'), TypeError, "'str' object cannot be interpreted as an integer"),
    (lambda: o.has_exc(1.5), TypeError, "'float' object cannot be interpreted as an integer"),
    (lambda: o.has_exc(None), TypeError, "'NoneType' object cannot be interpreted as an integer"),
    (lambda: o.has_exc(1 << 100), OverflowError, 'Python int too large to convert to C int'),
    (lambda: o.has_exc(-(1 << 100)), OverflowError, 'Python int too large to convert to C int'),
    (lambda: o.stack_effect(), TypeError, 'stack_effect() takes at least 1 positional argument (0 given)'),
    (lambda: o.stack_effect(1, 2, 3), TypeError, 'stack_effect() takes at most 2 positional arguments (3 given)'),
    (lambda: o.stack_effect(1, 2, 3, 4), TypeError, 'stack_effect() takes at most 3 arguments (4 given)'),
    (lambda: o.stack_effect(opcode=1), TypeError, 'stack_effect() takes at least 1 positional argument (0 given)'),
    (lambda: o.stack_effect(1, opcode=2), TypeError, "stack_effect() got an unexpected keyword argument 'opcode'"),
    (lambda: o.stack_effect(1, oparg=2), TypeError, "stack_effect() got an unexpected keyword argument 'oparg'"),
    (lambda: o.stack_effect(1, x=2), TypeError, "stack_effect() got an unexpected keyword argument 'x'"),
    (lambda: o.stack_effect(1, 2, jump=None, x=2), TypeError, 'stack_effect() takes at most 3 arguments (4 given)'),
    (lambda: o.stack_effect(1, jump=1), ValueError, 'stack_effect: jump must be False, True or None'),
    (lambda: o.stack_effect(1, jump=0), ValueError, 'stack_effect: jump must be False, True or None'),
    (lambda: o.stack_effect(1, jump=[]), ValueError, 'stack_effect: jump must be False, True or None'),
    (lambda: o.stack_effect(1, jump="True"), ValueError, 'stack_effect: jump must be False, True or None'),
    (lambda: o.stack_effect('1', 0), TypeError, "'str' object cannot be interpreted as an integer"),
    (lambda: o.stack_effect(1 << 100), OverflowError, 'Python int too large to convert to C int'),
    (lambda: o.stack_effect(1, 1 << 100), OverflowError, 'Python int too large to convert to C long'),
    (lambda: o.stack_effect(1, -(1 << 100)), OverflowError, 'Python int too large to convert to C long'),
    (lambda: o.stack_effect(1, 1.5), TypeError, "'float' object cannot be interpreted as an integer"),
    (lambda: o.stack_effect(1, '1'), TypeError, "'str' object cannot be interpreted as an integer"),
    (lambda: o.stack_effect(1, object()), TypeError, "'object' object cannot be interpreted as an integer"),
    (lambda: o.stack_effect(1 << 100, object(), jump=1), OverflowError, 'Python int too large to convert to C int'),
    (lambda: o.stack_effect(1, object(), jump=1), TypeError, "'object' object cannot be interpreted as an integer"),
    (lambda: o.get_executor(), TypeError, "get_executor() missing required argument 'code' (pos 1)"),
    (lambda: o.get_executor(1), TypeError, "get_executor() missing required argument 'offset' (pos 2)"),
    (lambda: o.get_executor(1, 0, 3), TypeError, 'get_executor() takes at most 2 arguments (3 given)'),
    (lambda: o.get_executor(1, offset=0, x=1), TypeError, 'get_executor() takes at most 2 arguments (3 given)'),
    (lambda: o.get_executor(offset=0), TypeError, "get_executor() missing required argument 'code' (pos 1)"),
    (lambda: o.get_executor(code=1), TypeError, "get_executor() missing required argument 'offset' (pos 2)"),
    (lambda: o.get_executor(1, 0), TypeError, "expected a code object, not 'int'"),
    (lambda: o.get_executor(None, 0), TypeError, "expected a code object, not 'NoneType'"),
    (lambda: o.get_executor(1, "x"), TypeError, "'str' object cannot be interpreted as an integer"),
    (lambda: o.get_executor(code=1, offset=0), TypeError, "expected a code object, not 'int'"),
    (lambda: o.get_executor(1, offset=1 << 100), OverflowError, 'Python int too large to convert to C int'),
    (lambda: o.get_executor(1, code=2), TypeError, "get_executor() missing required argument 'offset' (pos 2)"),
    (lambda: o.get_executor(1, code=2, offset=0), TypeError, 'get_executor() takes at most 2 arguments (3 given)'),
    (lambda: o.get_intrinsic1_descs(1), TypeError, '_opcode.get_intrinsic1_descs() takes no arguments (1 given)'),
    (lambda: o.get_intrinsic1_descs(x=1), TypeError, '_opcode.get_intrinsic1_descs() takes no keyword arguments'),
    (lambda: o.get_intrinsic2_descs(1), TypeError, '_opcode.get_intrinsic2_descs() takes no arguments (1 given)'),
    (lambda: o.get_intrinsic2_descs(x=1), TypeError, '_opcode.get_intrinsic2_descs() takes no keyword arguments'),
    (lambda: o.get_special_method_names(1), TypeError, '_opcode.get_special_method_names() takes no arguments (1 given)'),
    (lambda: o.get_special_method_names(x=1), TypeError, '_opcode.get_special_method_names() takes no keyword arguments'),
    (lambda: o.get_nb_ops(1), TypeError, '_opcode.get_nb_ops() takes no arguments (1 given)'),
    (lambda: o.get_nb_ops(x=1), TypeError, '_opcode.get_nb_ops() takes no keyword arguments'),
    (lambda: o.get_specialization_stats(1), TypeError, '_opcode.get_specialization_stats() takes no arguments (1 given)'),
    (lambda: o.get_specialization_stats(x=1), TypeError, '_opcode.get_specialization_stats() takes no keyword arguments'),
]
for call, exception, message in cases:
    try:
        call()
    except exception as error:
        assert str(error) == message, (str(error), message)
    else:
        raise AssertionError((exception, message))

"#,
    );
}
