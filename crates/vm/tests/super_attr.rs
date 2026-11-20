//! `LOAD_SUPER_ATTR` and `LOAD_SUPER_METHOD`: `super().name` without a `super` object, against
//! CPython 3.14.6 (expectations recorded with it): methods, class methods, static methods and
//! properties through `super`, multiple inheritance order, the two-argument form, a shadowed
//! `super`, an unbound first argument, the first-execution `None` case and a replaced
//! builtin `super`.

mod support;

use abi::Value;
use objects::dict::{self, Dict};
use objects::{
    BuiltinType, Gc, MethodDef, NativeFn, PyResult, Rt, call as object_call, descr, intern,
};
use support::{config, describe_pending, repr_of, start_vm as start};
use vm::{Driver, Quicken, VmConfig, VmThread, call, callables, class, function};

const PROGRAM: &str = r#"class A:
    x = "A.x"
    def m(self, *a):
        return ("A.m", type(self).__name__, a)
    @classmethod
    def c(cls, *a):
        return ("A.c", cls.__name__, a)
    @staticmethod
    def s(*a):
        return ("A.s", a)
    @property
    def p(self):
        return ("A.p", type(self).__name__)
    def plain(*a):
        return ("A.plain", a.__len__())
class C(A):
    def m(self, *a):
        return ("C.m",) + super().m(*a)
class B(A):
    def m(self, *a):
        return super().m(*a) + (super().x, super().p)
    @classmethod
    def c(cls):
        return (super().c(3), super().plain())
    def s2(self):
        return super().s(4)
    def two(self):
        return (super(B, self).m(5), super(B, B).c())
    def missing(self):
        return super().nothing
    def zz(self):
        return super(B, self).zz
    def bad(self):
        return super(B, 1).m
    def deleted(self):
        del self
        return super().m()
    def shadow(self):
        super = lambda: A()
        return super().m()
class D(B, C):
    def m(self, *a):
        return ("D.m",) + super().m(*a)
class N(A):
    def z(self):
        return super().m
class Fake:
    def __init__(self, *a):
        self.n = a.__len__()
    def __getattr__(self, name):
        return ("fake", name, self.n)
def run(f):
    try:
        return f()
    except Exception as e:
        return (type(e).__name__, str(e))
b = B()
result = (
    run(lambda: b.m(0)),
    run(B.c),
    run(b.s2),
    run(b.two),
    run(b.missing),
    run(b.bad),
    run(b.deleted),
    run(b.shadow),
    run(lambda: D().m(9)),
    run(lambda: N.z(None)),
    run(lambda: N.z(None)),
)
def check_fake():
    return (b.missing(), b.zz())
"#;

/// `repr(result)` under CPython 3.14.6.
const RESULT: &str = "(('A.m', 'B', (0,), 'A.x', ('A.p', 'B')), (('A.c', 'B', (3,)), ('A.plain', 0)), ('A.s', (4,)), (('A.m', 'B', (5,)), ('A.c', 'B', ())), ('AttributeError', \"'super' object has no attribute 'nothing'\"), ('TypeError', 'super(type, obj): obj (instance of int) is not an instance or subtype of type (B).'), ('UnboundLocalError', \"cannot access local variable 'self' where it is not associated with a value\"), ('A.m', 'A', ()), ('D.m', 'C.m', 'A.m', 'D', (9,), 'A.x', ('A.p', 'D')), ('AttributeError', \"'super' object has no attribute 'm'\"), ('TypeError', 'super(type, obj): obj (instance of NoneType) is not an instance or subtype of type (N).'))";

/// `repr(check_fake())` after `builtins.super = Fake` under CPython 3.14.6.
const FAKE: &str = "(('fake', 'nothing', 0), ('fake', 'zz', 2))";

fn build_class_builtin(rt: &mut Rt, _this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    // SAFETY: this native function is installed only in a VM runtime.
    class::build_class(unsafe { VmThread::from_rt(rt) }, args, names)
}

static BUILD_CLASS: MethodDef =
    MethodDef::method("__build_class__", NativeFn::Keywords(build_class_builtin));

fn dict_put(vm: &mut VmThread, dictionary: Value, name: &'static str, value: Value) {
    let key = intern::intern_static(&mut vm.rt, name).expect("dict name");
    let dictionary = Gc::<Dict>::downcast(dictionary).expect("dict");
    dict::setitem(&mut vm.rt, dictionary, key, value).expect("dict insertion");
}

fn dict_get(vm: &mut VmThread, dictionary: Value, name: &'static str) -> Value {
    let key = intern::intern_static(&mut vm.rt, name).expect("dict name");
    let dictionary = Gc::<Dict>::downcast(dictionary).expect("dict");
    dict::lookup(&mut vm.rt, dictionary, key)
        .expect("lookup")
        .expect("present key")
}

/// Runs [`PROGRAM`]; returns the interpreter, its builtins and its globals.
fn program(config: VmConfig) -> (support::TestVm, Value, Value) {
    let mut vm = start(config);
    callables::install(&mut vm).expect("callable attributes");
    class::install(&mut vm).expect("super support");
    let builtins = dict::new(&mut vm.rt).expect("builtins");
    vm.set_builtins(builtins);
    for (name, ty) in [
        ("object", BuiltinType::Object),
        ("type", BuiltinType::Type),
        ("super", BuiltinType::Super),
        ("int", BuiltinType::Int),
        ("str", BuiltinType::Str),
        ("tuple", BuiltinType::Tuple),
        ("classmethod", BuiltinType::ClassMethod),
        ("staticmethod", BuiltinType::StaticMethod),
        ("property", BuiltinType::Property),
        ("Exception", BuiltinType::Exception),
    ] {
        let value = vm.rt.ty(ty).value(&vm.rt);
        dict_put(&mut vm, builtins, name, value);
    }
    let build =
        descr::new_native_function(&mut vm.rt, &BUILD_CLASS, Value::NONE).expect("build_class");
    dict_put(&mut vm, builtins, "__build_class__", build);
    let globals = dict::new(&mut vm.rt).expect("globals");
    let name = intern::intern_static(&mut vm.rt, "super_attr").expect("module name");
    dict_put(&mut vm, globals, "__name__", name);
    dict_put(&mut vm, globals, "__builtins__", builtins);
    let unit = vm::source::compile(
        &mut vm,
        PROGRAM.as_bytes(),
        "<super_attr>",
        &compiler::Options::default(),
    )
    .unwrap_or_else(|_| panic!("compile: {}", describe_pending(&mut vm)));
    let code = vm.load_code(&unit).expect("load compiled code");
    let function = function::new(&mut vm, code, globals, builtins).expect("module function");
    call::run_with_locals(&mut vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", describe_pending(&mut vm)));
    (vm, builtins, globals)
}

fn check(mut vm: support::TestVm, builtins: Value, globals: Value, mode: &str) {
    let result = dict_get(&mut vm, globals, "result");
    assert_eq!(repr_of(&mut vm, result), RESULT, "{mode}");
    // A replaced builtin `super` is called (with no arguments for `super()`) and the
    // attribute is taken from what it returns, as CPython's unspecialised instruction does.
    let fake = dict_get(&mut vm, globals, "Fake");
    dict_put(&mut vm, builtins, "super", fake);
    let check_fake = dict_get(&mut vm, globals, "check_fake");
    let value = object_call::call(&mut vm.rt, check_fake, &[], Value::NONE)
        .unwrap_or_else(|_| panic!("{mode}: {}", describe_pending(&mut vm)));
    assert_eq!(repr_of(&mut vm, value), FAKE, "{mode}");
}

#[test]
fn super_attribute_loads_match_cpython_in_every_driver_mode() {
    for (driver, reenter) in support::MODES {
        let (vm, builtins, globals) = program(config(driver, reenter, false));
        check(
            vm,
            builtins,
            globals,
            &format!("{driver:?} reenter={reenter}"),
        );
    }
}

#[test]
fn super_attribute_loads_match_cpython_in_every_quickening_mode() {
    for quicken in [Quicken::On, Quicken::Off, Quicken::DeoptStress] {
        let (vm, builtins, globals) = program(VmConfig {
            quicken,
            ..config(Driver::Match, false, false)
        });
        check(vm, builtins, globals, &format!("{quicken:?}"));
    }
}

#[test]
fn super_attribute_loads_keep_their_operands_alive_under_gc_stress() {
    let (vm, builtins, globals) = program(config(Driver::Threaded, false, true));
    check(vm, builtins, globals, "gc stress");
}
