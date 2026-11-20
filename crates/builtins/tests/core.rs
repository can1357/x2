//! Core builtin behavior. Source tests require the calls/access/data/exception handlers.
//!
//! Budget by design (not timed here): 9 normally bootstrapped Match interpreters;
//! 8 normal programs and 1 focused print-rooting program under stress, with 2 print
//! calls and an allocating __str__. Code preparation/imports are never stressed.
//! No driver or step-reenter matrix is repeated in this target.

#[path = "../../vm/tests/support/mod.rs"]
mod support;

use abi::Value;
use objects::dict::Dict;
use objects::{Gc, dict, intern};
use vm::{VmThread, call, function};

fn interpreter() -> Box<vm::Interpreter> {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    vm.rt.heap_mut().set_stress(gc::Stress::Off);
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    interp
}
fn run(vm: &mut VmThread, source: &str) -> Value {
    run_with_stress(vm, source, gc::Stress::Off)
}

fn run_with_stress(vm: &mut VmThread, source: &str, stress: gc::Stress) -> Value {
    let unit = vm::source::compile(
        vm,
        source.as_bytes(),
        "<core test>",
        &compiler::Options::default(),
    )
    .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::exact(globals).expect("dict");
    let name = intern::intern_static(&mut vm.rt, "__name__").expect("key");
    let value = intern::intern_static(&mut vm.rt, "__main__").expect("name");
    dict::setitem(&mut vm.rt, namespace, name, value).expect("module name");
    let function = function::new(vm, code, globals, vm.builtins()).expect("function");
    let previous = vm.rt.heap().stress();
    vm.rt.heap_mut().set_stress(stress);
    let result = call::run_with_locals(vm, function, globals);
    vm.rt.heap_mut().set_stress(previous);
    result.unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    globals
}
fn value(vm: &mut VmThread, namespace: Value, name: &'static str) -> Value {
    let key = intern::intern_static(&mut vm.rt, name).expect("key");
    dict::getitem(
        &mut vm.rt,
        Gc::<Dict>::exact(namespace).expect("namespace"),
        key,
    )
    .expect("value")
}

#[test]
fn installs_modules_types_exceptions_and_process_inputs() {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    vm.rt.heap_mut().set_stress(gc::Stress::Off);
    builtins::install_with_options(
        vm,
        &builtins::InstallOptions {
            argv: vec!["example.py".into(), "one".into(), "--two".into()],
            path: Some(vec!["custom".into()]),
            ..builtins::InstallOptions::default()
        },
    )
    .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = run(
        vm,
        "import sys\nimport builtins\nassert sys.argv == ['example.py', 'one', '--two']\nassert sys.path == ['custom']\nassert sys.modules['builtins'] is builtins\nassert sys.modules['sys'] is sys\nassert IOError is OSError\nassert issubclass(ExceptionGroup, BaseExceptionGroup)\nassert builtins.Ellipsis is ...\nassert builtins.__name__ == 'builtins'\nassert builtins.__spec__.name == 'builtins'\nassert builtins.__spec__.origin == 'built-in'\nassert sys.version_info[:3] == (3, 15, 2)\nassert sys.float_info.mant_dig == 53\nresult = sys.getdefaultencoding()\n",
    );
    assert_eq!(support::text(value(vm, globals, "result")), "utf-8");
}

#[test]
fn native_typing_namespace_does_not_shadow_stdlib_modules() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        "import sys\nimport _typing\nassert 'typing' not in sys.modules\nassert 'types' not in sys.modules\nassert sorted(vars(_typing)) == ['Generic', 'NoDefault', 'ParamSpec', 'ParamSpecArgs', 'ParamSpecKwargs', 'TypeAliasType', 'TypeVar', 'TypeVarTuple', 'Union', '__doc__', '__loader__', '__name__', '__package__', '__spec__', '_idfunc']\nassert _typing.__doc__ == 'Primitives and accelerators for the typing module.\\n'\nassert _typing.Generic.__new__ is object.__new__\nclass Box[T]:\n    parameter = T\n    def get(self): return T\np = Box.__type_params__[0]\nassert Box.parameter is p\nassert Box().get() is p\nassert str(Box[int]) == '__main__.Box[int]'\n",
    );
    assert!(vm.registered_type(&builtins::sys::NAMESPACE_TYPE).is_some());
}

#[test]
fn print_only_requires_write_and_preserves_evaluation_order() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    let globals = run_with_stress(
        vm,
        "events = []\nclass Sink:\n    def write(self, value):\n        events.append(('write', value))\n    def flush(self):\n        events.append(('flush',))\nclass Text:\n    def __str__(self):\n        events.append(('str',))\n        return ''.join(('val', 'ue'))\nsink = Sink()\nprint(Text(), 3, sep=':', end='!', file=sink, flush=True)\nassert events == [('str',), ('write', 'value'), ('write', ':'), ('write', '3'), ('write', '!'), ('flush',)]\nclass WriteOnly:\n    def write(self, value):\n        events.append(value)\nprint(file=WriteOnly())\nassert events[-1] == '\\n'\ntry:\n    print(sep=1)\nexcept TypeError as error:\n    result = str(error)\n",
        gc::Stress::On,
    );
    assert_eq!(
        support::text(value(vm, globals, "result")),
        "sep must be None or a string, not int"
    );
}

#[test]
fn filtered_range_count_preserves_calls_effects_and_scope() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"import sys
def filtered(values):
    x = 'outer'
    try:
        return len([x * 3 for x in values if x & 4]), x
    except ArithmeticError:
        return x

for start, stop, step in ((-13, 19, 1), (17, -25, -2), (3, 88, 8), (-10, 26, 3),
                          (10, 1, 1), (2**48, 2**48 + 10, 1)):
    r = range(start, stop, step)
    expected = [x for x in r if x & 4]
    assert filtered(r) == (len(expected), 'outer')

saved = len
def rebind():
    global len
    len = lambda xs: ('shadow', xs)
    return range(6)
assert len([2 * x for x in rebind() if 4 & x]) == 2
assert filtered(range(6)) == (('shadow', [12, 15]), 'outer')
del len

events = []
class Item:
    def __and__(self, mask):
        events.append(('and', mask))
        return True
    def __mul__(self, factor):
        events.append(('mul', factor))
        raise ArithmeticError
def range_replacement():
    events.append('iter')
    yield Item()
    events.append('overread')
assert filtered(range_replacement()) == 'outer'
assert events == ['iter', ('and', 4), ('mul', 3)]

events.clear()
def profile(frame, event, arg):
    if arg is saved and event == 'c_call':
        events.append('len')
sys.setprofile(profile)
try:
    assert filtered(range(6)) == (2, 'outer')
finally:
    sys.setprofile(None)
assert events == ['len']
",
    );
}

#[test]
fn input_uses_replaced_streams_and_strips_only_one_line_ending() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        "import sys\nevents = []\nclass Reader:\n    def readline(self):\n        return 'answer\\r\\n'\nclass Writer:\n    def write(self, text):\n        events.append(text)\n    def flush(self):\n        events.append('flush')\nsys.stdin = Reader()\nsys.stdout = Writer()\nassert input('prompt') == 'answer\\r'\nassert events == ['prompt', 'flush']\n",
    );
}

#[test]
fn exec_eval_compile_separate_mappings_and_syntax_locations() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        "g = {}\nl = {}\nassert exec('answer = 40 + 2', g, l) is None\nassert l['answer'] == 42\nassert 'answer' not in g\nassert '__builtins__' in g\nassert eval(' answer + 1', g, l) == 43\ncode = compile('answer * 2', 'dynamic.py', 'eval')\nassert eval(code, g, l) == 84\nexec(compile('answer = 9', 'dynamic.py', 'exec'), g, l)\nassert l['answer'] == 9\ntry:\n    compile('x =', 'bad.py', 'exec')\nexcept SyntaxError as error:\n    assert error.filename == 'bad.py'\n    assert error.lineno == 1\n    assert error.offset == 4\n    assert error.text == 'x =\\n'\nelse:\n    raise AssertionError('SyntaxError expected')\n",
    );
}

#[test]
fn locals_vars_globals_and_sys_exception_state() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        "import sys\nassert locals() is globals()\nassert vars() is locals()\nclass Object:\n    pass\no = Object()\no.answer = 42\nassert vars(o) == {'answer': 42}\nassert 'o' in dir()\nassert sys.exception() is None\nassert sys.exc_info() == (None, None, None)\ntry:\n    raise ValueError('value')\nexcept ValueError as error:\n    assert sys.exception() is error\n    assert sys.exc_info()[0] is ValueError\n    assert sys.exc_info()[1] is error\nassert sys.exception() is None\ntry:\n    sys.exit(('a', 'b'))\nexcept SystemExit as error:\n    assert error.code == ('a', 'b')\n",
    );
}

#[test]
fn pep695_values_are_lazy_cached_and_have_native_attributes() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"import typing
events = []
def bound():
    events.append('bound')
    return int
def default():
    events.append('default')
    return str
def function[**P, *Ts, T: bound() = default()]():
    pass
P, Ts, T = function.__type_params__
assert repr(T) == 'T', ('TypeVar repr', repr(T))
assert repr(P) == 'P', ('ParamSpec repr', repr(P))
assert repr(Ts) == 'Ts', ('TypeVarTuple repr', repr(Ts))
assert (Ts.__bound__, Ts.__covariant__, Ts.__contravariant__, Ts.__infer_variance__) == (None, False, False, True), 'TypeVarTuple variance members'
built = typing.TypeVarTuple('Built', bound='int', covariant=True)
assert (built.__bound__, built.__covariant__, built.__infer_variance__, repr(built)) == ('int', True, False, '+Built'), 'TypeVarTuple 3.15 keywords'
assert repr(typing.TypeVarTuple('Plain')) == '~Plain', 'TypeVarTuple invariant repr'
assert type(type(Ts).__dict__['__bound__']).__name__ == 'member_descriptor', 'TypeVarTuple members'
assert T.__infer_variance__ is True, 'TypeVar inferred variance'
assert T.has_default(), 'TypeVar default marker'
assert not P.has_default(), 'ParamSpec absent default marker'
assert P.__default__ is typing.NoDefault, 'ParamSpec NoDefault identity'
assert events == [], ('declaration must not evaluate bound/default', events)
assert T.__bound__ is int, 'first lazy bound evaluation'
assert T.__bound__ is int, 'cached lazy bound'
assert events == ['bound'], ('bound evaluated once', events)
assert T.__default__ is str, 'lazy default evaluation'
assert events == ['bound', 'default'], ('bound/default evaluation order', events)
assert T.evaluate_bound() is int, 'direct bound evaluator result'
assert events == ['bound', 'default', 'bound'], ('direct evaluator bypasses bound cache', events)
for parameter in (T, P, Ts):
    assert parameter.__module__ == 'typing', ('intrinsic type parameter module', parameter, parameter.__module__)
    assert type(parameter).__module__ == 'typing', ('type parameter class module', parameter)
    parameter.extra = 42
    assert parameter.extra == 42, ('type parameter custom attribute', parameter)
    parameter.__module__ = 'changed'
    assert parameter.__module__ == 'changed', ('type parameter module reassignment', parameter)
    del parameter.__module__
    assert parameter.__module__ == 'typing', ('deleted type parameter module fallback', parameter)
    try:
        vars(parameter)
    except TypeError as error:
        assert str(error) == 'vars() argument must have __dict__ attribute', ('hidden type parameter dictionary', str(error))
    else:
        raise AssertionError('type parameter dictionary must not be exposed')
for constructor in (typing.TypeVar, typing.ParamSpec, typing.TypeVarTuple):
    explicit = constructor('Explicit')
    assert explicit.__module__ == '__main__', ('explicit constructor module', constructor, explicit.__module__)
type Alias[U] = list[U]
assert Alias.__name__ == 'Alias', ('TypeAliasType name', Alias.__name__)
assert Alias.__module__ == '__main__', ('TypeAliasType instance module', Alias.__module__)
assert type(Alias).__module__ == 'typing', ('TypeAliasType class module', type(Alias).__module__)
assert Alias.__parameters__ == Alias.__type_params__, 'TypeAliasType parameters'
assert repr(Alias.__value__) == 'list[U]', ('TypeAliasType value repr', repr(Alias.__value__))
assert repr(Alias[int]) == '__main__.Alias[int]', ('TypeAliasType subscript repr', repr(Alias[int]))
class Generic[T]:
    pass
assert Generic.__parameters__ == Generic.__type_params__, 'Generic class parameters'
assert repr(Generic[int]).endswith('Generic[int]'), ('Generic class subscript repr', repr(Generic[int]))
",
    );
}

#[test]
fn compile_optimization_and_future_annotations_are_honored() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        "namespace = {}\nexec(compile('assert False\\nresult = __debug__', 'optimized.py', 'exec', optimize=1), namespace)\nassert namespace['result'] is False\nexec(compile('def f(x: Missing): pass', 'future.py', 'exec', flags=0x1000000), namespace)\nassert namespace['f'].__annotations__ == {'x': 'Missing'}\n",
    );
}
