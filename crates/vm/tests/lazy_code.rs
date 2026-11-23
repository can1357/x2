//! Lazy execution state (docs/contracts/vm.md §11.1): a code object gets its cache arrays at
//! its first execution, through the lazy entry, on every driver and mode; a failed
//! materialisation raises `MemoryError` and leaves the code callable.

mod support;

use abi::{Op, Value};
use objects::dict::{self, Dict};
use objects::{Exc, Gc, MethodDef, Name, NativeFn, PyResult, Rt, attribute, descr, intern};
use support::{MODES, config, describe_pending, int, repr_of, start_vm as start};
use vm::code::{self, Code, CodeReplace};
use vm::function::Function;
use vm::{VmConfig, VmThread, call, coro, function};

/// An interpreter for `config` with the protocols source programs use.
fn interpreter(config: VmConfig) -> support::TestVm {
    let mut vm = start(config);
    vm::callables::install(&mut vm).expect("callable attributes");
    coro::install(&mut vm).expect("resumable protocols");
    vm::modules::install(&mut vm).expect("module attributes");
    vm::class::install(&mut vm).expect("class protocols");
    vm
}

/// `__build_class__` for class statements (the fixture has no builtins module).
static BUILD_CLASS: MethodDef =
    MethodDef::method("__build_class__", NativeFn::Keywords(build_class));

fn build_class(rt: &mut Rt, _this: Value, args: &[Value], keywords: Value) -> PyResult<Value> {
    // SAFETY: the fixture always invokes this native callable on a VmThread runtime.
    vm::class::build_class(unsafe { VmThread::from_rt(rt) }, args, keywords)
}

/// Runs `source` as a module (with `ValueError` and `__build_class__` bound) and returns its
/// namespace.
fn run(vm: &mut VmThread, source: &str) -> Gc<Dict> {
    let unit = vm::source::compile(
        vm,
        source.as_bytes(),
        "<test>",
        &compiler::Options::default(),
    )
    .unwrap_or_else(|_| panic!("compile: {}", describe_pending(vm)));
    let code = vm.load_code(&unit).expect("load");
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::downcast(globals).expect("dict");
    let module_key = vm.rt.name(Name::DunderName);
    let module_name = intern::intern_static(&mut vm.rt, "__lazy_test__").expect("name");
    dict::setitem(&mut vm.rt, namespace, module_key, module_name).expect("module name");
    let ty = vm.rt.ty(Exc::ValueError.builtin());
    let (name, value) = (ty.name.get(), ty.value(&vm.rt));
    dict::setitem(&mut vm.rt, namespace, name, value).expect("ValueError");
    let build =
        descr::new_native_function(&mut vm.rt, &BUILD_CLASS, Value::NONE).expect("build class");
    let key = intern::intern_static(&mut vm.rt, "__build_class__").expect("key");
    dict::setitem(&mut vm.rt, namespace, key, build).expect("build class binding");
    let function = function::new(vm, code, globals, globals).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("run: {}", describe_pending(vm)));
    namespace
}

/// The global `name` of `namespace`.
fn global(vm: &mut VmThread, namespace: Gc<Dict>, name: &'static str) -> Value {
    let key = intern::intern_static(&mut vm.rt, name).expect("key");
    dict::lookup(&mut vm.rt, namespace, key)
        .expect("lookup")
        .unwrap_or_else(|| panic!("no global {name}"))
}

/// The code of the function bound to `name`.
fn code_of(vm: &mut VmThread, namespace: Gc<Dict>, name: &'static str) -> Gc<Code> {
    let value = global(vm, namespace, name);
    Gc::<Function>::exact(value).expect("a function").code()
}

/// Whether the entry of `code`'s execution copy is `ENTER` again (not the lazy byte).
fn entry_restored(code: Gc<Code>) -> bool {
    // SAFETY: word 0 of the execution copy exists.
    unsafe { code.at(0).read() }.op() == Some(Op::ENTER)
}

const CALLS: &str = "\
class Box:
    def __init__(self, y):
        self.y = y
def unused(x):
    return x.y + g(x)
def used(x):
    return x.y
result = used(Box(5))
";

#[test]
fn a_function_that_never_runs_has_no_cache_arrays() {
    for (driver, step_reenter) in MODES {
        let mut vm = interpreter(config(driver, step_reenter, false));
        let namespace = run(&mut vm, CALLS);
        let result = global(&mut vm, namespace, "result");
        assert_eq!(result, int(5));
        let unused = code_of(&mut vm, namespace, "unused");
        assert!(!unused.is_prepared(), "{driver:?} {step_reenter}");
        assert!(unused.at(0).is_null());
        let key = intern::intern_static(&mut vm.rt, "co_code").expect("co_code name");
        let value = unused.value(&vm.rt);
        let bytes = attribute::getattr(&mut vm.rt, value, key).expect("co_code");
        assert!(objects::bytes::len(bytes).is_some_and(|n| n > 0));
        assert!(
            unused.is_prepared(),
            "reading co_code prepares, but does not run"
        );
        assert!(!unused.is_materialised(), "{driver:?} {step_reenter}");
        assert!(unused.attr_sites().is_empty() && unused.global_sites().is_empty());
        assert!(!entry_restored(unused));
        assert_eq!(unused.execution_op(0), Some(Op::ENTER));
        assert_eq!(unused.attr_site_count(), 1);
        let y = intern::intern_static(&mut vm.rt, "y").expect("intern");
        assert_eq!(unused.attr_name(0), y);
        assert_eq!(
            unused
                .site_state(abi::SiteKind::Attr, 0)
                .map(|state| state.counter),
            Some(vm::quicken::COLD),
            "an unmaterialised site reports cold"
        );
        let used = code_of(&mut vm, namespace, "used");
        assert!(used.is_materialised() && entry_restored(used));
        assert_eq!(used.attr_sites()[0].name, y);
        vm.rt.heap().verify().expect("heap verifies");
    }
}

#[test]
fn the_first_call_materialises_once() {
    let mut vm = interpreter(config(vm::Driver::Threaded, false, false));
    let namespace = run(&mut vm, CALLS);
    let used = code_of(&mut vm, namespace, "used");
    let sites = used.attr_sites().as_ptr();
    let callable = global(&mut vm, namespace, "used");
    let five = global(&mut vm, namespace, "result");
    for _ in 0..3 {
        // `used(5)` raises AttributeError, after the entry: the arrays stay the same.
        assert!(call::call_python(&mut vm, callable, &[five], Value::NONE).is_err());
        vm.rt.clear_exception();
        assert_eq!(used.attr_sites().as_ptr(), sites);
        assert!(entry_restored(used));
    }
}

#[test]
fn nested_closures_share_one_load_block_but_link_on_each_first_call() {
    for (driver, step_reenter) in MODES {
        let mut vm = interpreter(config(driver, step_reenter, true));
        let namespace = run(
            &mut vm,
            "\
def factory(bias):
    def inner(x=1, *, offset=2):
        'a deferred docstring'
        return bias + x + offset
    return inner
left = factory(10)
right = factory(20)
",
        );
        let left = global(&mut vm, namespace, "left");
        let right = global(&mut vm, namespace, "right");
        let left_fn = Gc::<Function>::exact(left).expect("function");
        let right_fn = Gc::<Function>::exact(right).expect("function");
        let code = left_fn.code();
        assert_eq!(code, right_fn.code());
        assert!(!code.is_prepared());
        let doc_key = vm.rt.name(Name::Doc);
        let doc = attribute::getattr(&mut vm.rt, left, doc_key).expect("doc");
        assert_eq!(repr_of(&mut vm, doc), "'a deferred docstring'");
        assert!(!code.is_prepared());
        assert_eq!(
            call::call_python(&mut vm, left, &[], Value::NONE).expect("left call"),
            int(13)
        );
        assert!(code.is_prepared() && code.is_materialised());
        let entry = left_fn.entry();
        assert!(!entry.is_null());
        assert!(right_fn.entry().is_null());
        assert_eq!(
            call::call_python(&mut vm, right, &[int(4)], Value::NONE).expect("right call"),
            int(26)
        );
        assert_eq!(right_fn.entry(), entry);
    }
}

#[test]
fn generators_and_recursion_pass_through_the_entry() {
    for (driver, step_reenter) in MODES {
        let mut vm = interpreter(config(driver, step_reenter, false));
        let namespace = run(
            &mut vm,
            "def numbers():\n    yield 1\n    yield 2\nmade = numbers()\n",
        );
        let numbers = code_of(&mut vm, namespace, "numbers");
        assert!(
            !numbers.is_materialised(),
            "creating a generator runs nothing"
        );
        let namespace = run(
            &mut vm,
            "\
def numbers():
    yield 1
    yield 2
def fact(n):
    return 1 if n < 2 else n * fact(n - 1)
total = 0
for value in numbers():
    total += value
result = (total, fact(10))
",
        );
        let result = global(&mut vm, namespace, "result");
        assert_eq!(repr_of(&mut vm, result), "(3, 3628800)");
        for name in ["numbers", "fact"] {
            let code = code_of(&mut vm, namespace, name);
            assert!(code.is_materialised() && entry_restored(code), "{name}");
        }
    }
}

#[test]
fn a_quickened_generator_call_prepares_a_later_callee() {
    let mut vm = interpreter(config(vm::Driver::Match, false, false));
    let namespace = run(
        &mut vm,
        "\
def warm():
    yield 3
def cold():
    yield 5
def first(make):
    for item in make():
        return item
i = 0
while i < 64:
    first(warm)
    i += 1
",
    );
    let cold = global(&mut vm, namespace, "cold");
    let first = global(&mut vm, namespace, "first");
    let cold_code = code_of(&mut vm, namespace, "cold");
    assert!(!cold_code.is_prepared());
    assert_eq!(
        call::call_python(&mut vm, first, &[cold], Value::NONE).expect("switch generator"),
        int(5)
    );
    assert!(cold_code.is_prepared() && cold_code.is_materialised());
}

#[test]
fn a_failed_materialisation_raises_memory_error_and_leaves_the_code_callable() {
    for (driver, step_reenter) in MODES {
        let mut vm = interpreter(config(driver, step_reenter, false));
        let namespace = run(&mut vm, "def twice(x):\n    return x * 2\n");
        let twice = code_of(&mut vm, namespace, "twice");
        let callable = global(&mut vm, namespace, "twice");
        vm.fail_next_materialisation();
        assert!(call::call_python(&mut vm, callable, &[int(4)], Value::NONE).is_err());
        let error = describe_pending(&mut vm);
        assert_eq!(error, "MemoryError: ", "{driver:?} {step_reenter}");
        assert!(!twice.is_materialised() && !entry_restored(twice));
        assert_eq!(vm.rt.th.depth, 0, "the frame was popped");
        let doubled = call::call_python(&mut vm, callable, &[int(4)], Value::NONE)
            .unwrap_or_else(|_| panic!("retry: {}", describe_pending(&mut vm)));
        assert_eq!(doubled, int(8));
        assert!(twice.is_materialised() && entry_restored(twice));
    }
}

#[test]
fn a_replaced_code_object_materialises_on_its_own_first_run() {
    let mut vm = interpreter(config(vm::Driver::Match, false, false));
    let namespace = run(
        &mut vm,
        "def twice(x):\n    return x * 2\nwarm = twice(1)\n",
    );
    let original = code_of(&mut vm, namespace, "twice");
    assert!(original.is_materialised());
    let copy = code::replace(&mut vm, original, &CodeReplace::default()).expect("replace");
    assert!(!copy.is_materialised() && !entry_restored(copy));
    let globals = namespace.value(&vm.rt);
    let function = function::new(&mut vm, copy, globals, globals).expect("function");
    let callable = function.value(&vm.rt);
    let result = call::call_python(&mut vm, callable, &[int(21)], Value::NONE)
        .unwrap_or_else(|_| panic!("call: {}", describe_pending(&mut vm)));
    assert_eq!(result, int(42));
    assert!(copy.is_materialised() && entry_restored(copy));
}
