//! Oracle-derived AST schema, syntax conversions and real inspect/dataclasses clients.
//!
//! Design counts: one Match driver; five non-stress interpreters cover the full
//! schema, 14 AST fixtures, nine corpus programs and stdlib clients. One additional
//! stress interpreter imports only `_ast` and exercises eight nodes; no driver matrix.

#[path = "../src/stdlib/ast/oracle_vectors.rs"]
mod oracle;
mod support;

use abi::Value;
use objects::{Gc, dict, intern, string};
use vm::{VmThread, call, function};

fn interpreter() -> Box<VmThread> {
    interpreter_with_config(support::config(vm::Driver::Match, false, false))
}

fn interpreter_with_config(config: vm::VmConfig) -> Box<VmThread> {
    let mut vm = support::start(config);
    builtins::install(&mut vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(&mut vm)));
    vm::import::register_native(&mut vm, "_ast", builtins::stdlib::ast::init);
    vm::import::register_native(&mut vm, "_opcode", builtins::stdlib::opcode::init);
    vm::import::register_native(&mut vm, "_tokenize", builtins::stdlib::tokenize::init);
    vm
}

fn run(vm: &mut VmThread, source: &str, inputs: &[(&'static str, Value)]) {
    let unit = support::compile(vm, source, "<ast test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let mapping = Gc::<dict::Dict>::exact(globals).expect("dict");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("name key");
    let name = intern::intern_static(&mut vm.rt, "__main__").expect("module name");
    dict::setitem(&mut vm.rt, mapping, key, name).expect("module name");
    for &(key, value) in inputs {
        let key = intern::intern_static(&mut vm.rt, key).expect("input key");
        dict::setitem(&mut vm.rt, mapping, key, value).expect("input");
    }
    let function = function::new(vm, code, globals, vm.builtins()).expect("module function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn native_ast_fields_and_replacement_survive_gc_stress() {
    let mut vm = interpreter_with_config(support::config(vm::Driver::Match, false, true));
    run(
        &mut vm,
        r#"
import _ast as ast
name = ast.Name('held', ast.Load())
replacement = name.__replace__(id='other')
tree = ast.Expression(ast.List([name, replacement], name.ctx))
for value in ['first', 'second']:
    tree.body.elts.append(ast.Name(value, name.ctx))
del name, replacement
assert [node.id for node in tree.body.elts] == ['held', 'other', 'first', 'second']
copied = tree.body.elts[0].__replace__(id='copied')
reduced = copied.__reduce__()
assert reduced[0] is ast.Name and reduced[1] == (None, None)
assert reduced[2]['id'] == 'copied'
assert reduced[2]['ctx'] is tree.body.ctx
assert repr(copied) == "Name(id='copied', ctx=Load())"
"#,
        &[],
    );
}

#[test]
fn entire_generated_class_schema_matches_cpython() {
    run(&mut interpreter(), oracle::SCHEMA, &[]);
}

#[test]
fn source_dump_unparse_walk_and_byte_positions() {
    let mut vm = interpreter();
    for &(name, source, expected) in oracle::VECTORS {
        let source = string::from_str(&mut vm.rt, source).expect("source");
        let expected = string::from_str(&mut vm.rt, expected).expect("expected");
        let name = string::from_str(&mut vm.rt, name).expect("fixture name");
        run(
            &mut vm,
            r"
import ast
tree = ast.parse(source)
assert ast.dump(tree) == expected, (fixture, ast.dump(tree), expected)
assert list(ast.walk(tree))[0] is tree
copy = compile(tree, '<copy>', 'exec', ast.PyCF_ONLY_AST)
assert copy is not tree and ast.dump(copy) == expected
assert ast.dump(ast.parse(ast.unparse(tree))) == expected
",
            &[
                ("source", source),
                ("expected", expected),
                ("fixture", name),
            ],
        );
    }
    run(&mut vm, POSITION_AND_LITERAL, &[]);
}

const POSITION_AND_LITERAL: &str = r#"
import ast
x = ast.parse('é = "😀"\n').body[0]
assert (x.lineno, x.col_offset, x.end_lineno, x.end_col_offset) == (1, 0, 1, 11)
assert x.targets[0].end_col_offset == 2
assert x.value.col_offset == 5 and x.value.end_col_offset == 11
assert ast.literal_eval("{'x': [1, -2, 3.5, None], 'y': (True, b'a')}") == {'x': [1, -2, 3.5, None], 'y': (True, b'a')}
assert ast.literal_eval('1+2j') == 1+2j
f = ast.parse('(int, str) -> bool', mode='func_type')
assert isinstance(f, ast.FunctionType) and len(f.argtypes) == 2
assert ast.parse('x=1').body[0].targets[0].ctx is ast.parse('y=2').body[0].targets[0].ctx
assert ast.Load() is not ast.Load()
assert ast.dump(ast.parse('x=1 # ordinary comment\n', type_comments=True)) == ast.dump(ast.parse('x=1'))
for source in [
    '# coding: latin-1\nvalue = "é"\n',
    '# coding: ascii\nvalue = "é"\n',
    '# coding: nonexistent-encoding\nvalue = "é"\n',
    b'# coding: latin-1\nvalue = "\xe9"\n',
]:
    tree = ast.parse(source)
    assert tree.body[0].value.value == 'é'
    assert (tree.body[0].value.col_offset, tree.body[0].value.end_col_offset) == (8, 12)
for source in [
    '# coding: latin-1\né =\n',
    b'# coding: latin-1\n\xe9 =\n',
    '# coding: ascii\r\né =\r\n',
]:
    try:
        ast.parse(source)
    except SyntaxError as error:
        assert (error.text, error.lineno, error.offset) == ('é =\n', 2, 4)
    else:
        raise AssertionError('invalid assignment must fail after source decoding')
"#;

#[test]
fn constructors_defaults_warnings_replace_and_reduce() {
    run(&mut interpreter(), CONSTRUCTORS, &[]);
}

const CONSTRUCTORS: &str = r#"
import ast
import warnings
n = ast.Name('x')
assert isinstance(n.ctx, ast.Load)
assert n._fields == ('id', 'ctx')
assert repr(n) == "Name(id='x', ctx=Load())"
assert n.__reduce__() == (ast.Name, (None, None), {'id': 'x', 'ctx': n.ctx})
n.extra = 4
m = n.__replace__(id='y')
assert m.id == 'y' and m.ctx is n.ctx and not hasattr(m, 'extra')
a = ast.arguments()
b = ast.arguments()
assert a.args == [] and a.args is not b.args
assert a.vararg is None and a.kwarg is None
assert ast.Constant(1).kind is None
assert ast.Name.__match_args__ == ('id', 'ctx')
assert issubclass(ast.FunctionDef, ast.stmt)
assert issubclass(ast.TypeVar, ast.type_param)
with warnings.catch_warnings(record=True) as records:
    warnings.simplefilter('always')
    value = ast.Name(foo=1)
assert len(records) == 2
messages = {str(w.message) for w in records}
assert messages == {
    "Name.__init__ got an unexpected keyword argument 'foo'. Support for arbitrary keyword arguments is deprecated and will be removed in Python 3.15.",
    "Name.__init__ missing 1 required positional argument: 'id'. This will become an error in Python 3.15.",
}
assert value.foo == 1 and not hasattr(value, 'id')
for operation, message in [
    (lambda: ast.Name(1, 2, 3), 'Name constructor takes at most 2 positional arguments'),
    (lambda: ast.Name('x', id='y'), "Name got multiple values for argument 'id'"),
    (lambda: n.__replace__(bad=1), "Name.__replace__ got an unexpected keyword argument 'bad'."),
]:
    try:
        operation()
    except TypeError as error:
        assert str(error) == message
    else:
        raise AssertionError(message)
class User(ast.AST):
    _fields = ('name',)
u = User('hello')
assert u.name == 'hello'
n.id = n
assert repr(n).startswith('Name(id=Name(...)')
"#;

#[test]
fn compile_objects_context_validation_copy_and_optimization() {
    run(&mut interpreter(), COMPILE_OBJECTS, &[]);
}

const COMPILE_OBJECTS: &str = r#"
import ast
for literal in [-42, (1, -2, 'x'), 1+2j, b'a', None, True]:
    root = ast.fix_missing_locations(ast.Expression(ast.Constant(literal)))
    assert eval(compile(root, '<ast>', 'eval')) == literal
    copied = compile(root, '<ast>', 'eval', ast.PyCF_ONLY_AST)
    assert copied is not root and copied.body is not root.body
    assert copied.body.value == literal
root = ast.parse('result = 4 + 5')
namespace = {}
exec(compile(root, '<ast>', 'exec'), namespace)
assert namespace['result'] == 9
root.body[0].value = ast.copy_location(ast.Constant(12), root.body[0].value)
exec(compile(root, '<ast>', 'exec'), namespace)
assert namespace['result'] == 12
for root, mode, message in [
    (ast.Expression(ast.Name('x', ast.Store())), 'eval', 'expression must have Load context but has Store instead'),
    (ast.Expression(ast.BoolOp(ast.And(), [ast.Constant(1)])), 'eval', 'BoolOp with less than 2 values'),
    (ast.Expression(ast.Compare(ast.Constant(1), [], [])), 'eval', 'Compare with no comparators'),
    (ast.Expression(ast.Dict([ast.Constant(1)], [])), 'eval', "Dict doesn't have the same number of keys as values"),
    (ast.Module([ast.Assign([], ast.Constant(1))], []), 'exec', 'empty targets on Assign'),
]:
    ast.fix_missing_locations(root)
    try:
        compile(root, '<ast>', mode)
    except ValueError as error:
        assert str(error) == message
    else:
        raise AssertionError(message)
try:
    compile(ast.Module([], []), '<ast>', 'eval', ast.PyCF_ONLY_AST)
except TypeError as error:
    assert str(error) == 'expected Expression node, got Module'
else:
    raise AssertionError('root validation')
a = ast.parse('"doc"\nx=__debug__\n', optimize=2)
assert ast.dump(a) == "Module(body=[Assign(targets=[Name(id='x', ctx=Store())], value=Constant(value=False))])"
a = ast.parse('def f(): "doc"', optimize=2)
assert isinstance(a.body[0].body[0], ast.Pass)
"#;

#[test]
fn real_inspect_and_all_dataclasses_corpus_programs() {
    let mut vm = interpreter();
    run(&mut vm, INSPECT, &[]);
    for source in [
        include_str!("../../../corpus/t6/dataclasses/factory_isolation.py"),
        include_str!("../../../corpus/t6/dataclasses/frozen_errors.py"),
        include_str!("../../../corpus/t6/dataclasses/generated_methods.py"),
        include_str!("../../../corpus/t6/dataclasses/inheritance.py"),
        include_str!("../../../corpus/t6/dataclasses/ordering.py"),
        include_str!("../../../corpus/t6/dataclasses/post_init.py"),
        include_str!("../../../corpus/t6/dataclasses/recursive_conversion.py"),
        include_str!("../../../corpus/t6/dataclasses/replace_init_false.py"),
        include_str!("../../../corpus/t6/dataclasses/slots_kwonly.py"),
    ] {
        run(&mut vm, source, &[]);
    }
}

const INSPECT: &str = r"
import inspect
import dataclasses
import dis
def function(a, /, b=2, *args, c=3, **kwargs):
    return a+b
assert inspect.isfunction(function)
assert not inspect.isbuiltin(function)
assert inspect.iscode(function.__code__)
assert str(inspect.signature(function)) == '(a, /, b=2, *args, c=3, **kwargs)'
assert inspect.signature(function).bind(1, c=4).arguments == {'a': 1, 'c': 4}
class Sample:
    value = 3
    def method(self):
        return 4
assert dict(inspect.getmembers(Sample))['value'] == 3
assert inspect.ismethod(Sample().method)
assert dis.COMPILER_FLAG_NAMES[1] == 'OPTIMIZED'
@dataclasses.dataclass
class Point:
    x: int
    y: int = 9
assert str(inspect.signature(Point)) == '(x: int, y: int = 9) -> None'
assert dataclasses.asdict(Point(2)) == {'x': 2, 'y': 9}
";
