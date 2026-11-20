//! The argument binder (F7) against CPython 3.14.6's messages, recorded from the oracle:
//!
//! ```python
//! def f(alpha, beta=2, *, gamma, delta=4): pass
//! def g(a, b, c, /, d, **kw): pass
//! def h(a, b, /): pass
//! def k(a, b, c): pass
//! class C:
//!     def m(self, x): pass
//! def z(): pass
//! def y(*, a, b, c): pass
//! ```
//!
//! Each function's body is `ENTER; RETURN r` for the parameter under test, so successful
//! calls also show what was bound.

mod support;

use abi::{FRAME_HEADER_SLOTS, FUNC_SLOT, Ins, Op, Value};
use compiler::CodeFlags;
use objects::dict::{self, Dict};
use objects::string;
use objects::tuple::{self, Tuple};
use objects::{BuiltinType, Gc, intern};
use support::{
    config, describe_pending, function_unit, int, invoke, make_function, set, start_vm as start,
};
use vm::call::{self, call_ex_slow, run_with_locals};
use vm::function::FunctionField;
use vm::generator::{self, AnyGen, GenKind, GenState, Sent};
use vm::{Driver, VmThread};

/// A body returning register `slot`.
fn returning(slot: u8) -> Vec<Ins> {
    vec![Ins::ad(Op::ENTER, 0, 0), Ins::ad(Op::RETURN, slot, 0)]
}

fn fresh() -> support::TestVm {
    start(config(Driver::Match, false, false))
}

fn error(result: Result<Value, String>) -> String {
    match result {
        Ok(value) => panic!("expected a TypeError, got {value:?}"),
        Err(message) => message,
    }
}

#[test]
fn defaults_keyword_only_and_suggestions() {
    let mut vm = fresh();
    let mut unit = function_unit("f", &["alpha", "beta", "gamma", "delta"], returning(3));
    unit.argcount = 2;
    unit.kwonly = 2;
    let f = make_function(&mut vm, &unit);
    let defaults = tuple::from_slice(&mut vm.rt, &[int(2)]).expect("tuple");
    set(&mut vm, f, FunctionField::Defaults, defaults);
    let kwdefaults = dict::new(&mut vm.rt).expect("dict");
    let delta = intern::intern_static(&mut vm.rt, "delta").expect("intern");
    dict::setitem(
        &mut vm.rt,
        Gc::<Dict>::exact(kwdefaults).expect("dict"),
        delta,
        int(4),
    )
    .expect("setitem");
    set(&mut vm, f, FunctionField::KwDefaults, kwdefaults);

    assert_eq!(
        invoke(&mut vm, f, &[int(1), int(3)], &["gamma"]),
        Ok(int(4))
    );
    assert_eq!(
        error(invoke(
            &mut vm,
            f,
            &[int(1), int(1), int(2)],
            &["gamma", "alhpa"]
        )),
        "TypeError: f() got an unexpected keyword argument 'alhpa'. Did you mean 'alpha'?"
    );
    assert_eq!(
        error(invoke(&mut vm, f, &[int(1), int(2), int(3)], &[])),
        "TypeError: f() takes from 1 to 2 positional arguments but 3 were given"
    );
    assert_eq!(
        error(invoke(
            &mut vm,
            f,
            &[int(1), int(2), int(3), int(1)],
            &["gamma"]
        )),
        "TypeError: f() takes from 1 to 2 positional arguments but 3 positional arguments (and 1 keyword-only argument) were given"
    );
    assert_eq!(
        error(invoke(&mut vm, f, &[], &[])),
        "TypeError: f() missing 1 required positional argument: 'alpha'"
    );
    assert_eq!(
        error(invoke(&mut vm, f, &[int(1)], &[])),
        "TypeError: f() missing 1 required keyword-only argument: 'gamma'"
    );
    assert_eq!(vm.rt.th.depth, 0);
}

#[test]
fn positional_only_and_var_keywords() {
    let mut vm = fresh();
    let mut unit = function_unit("g", &["a", "b", "c", "d", "kw"], returning(4));
    unit.argcount = 4;
    unit.posonly = 3;
    unit.flags |= CodeFlags::VARKEYWORDS;
    let g = make_function(&mut vm, &unit);
    assert_eq!(
        error(invoke(&mut vm, g, &[int(1), int(2)], &["a", "b"])),
        "TypeError: g() missing 4 required positional arguments: 'a', 'b', 'c', and 'd'"
    );
    let kw = invoke(
        &mut vm,
        g,
        &[int(1), int(2), int(3), int(4), int(5)],
        &["d", "a"],
    )
    .expect("binds");
    let kw = Gc::<Dict>::exact(kw).expect("**kw is a dict");
    assert_eq!(dict::len(kw), 1);
    let a = intern::intern_static(&mut vm.rt, "a").expect("intern");
    assert_eq!(
        dict::lookup(&mut vm.rt, kw, a).expect("lookup"),
        Some(int(5))
    );

    let mut unit = function_unit("h", &["a", "b"], returning(0));
    unit.posonly = 2;
    let h = make_function(&mut vm, &unit);
    assert_eq!(
        error(invoke(&mut vm, h, &[int(1), int(1)], &["a"])),
        "TypeError: h() got some positional-only arguments passed as keyword arguments: 'a'"
    );
    assert_eq!(
        error(invoke(&mut vm, h, &[int(1), int(2), int(3)], &["b", "a"])),
        "TypeError: h() got some positional-only arguments passed as keyword arguments: 'a, b'"
    );
}

#[test]
fn missing_and_duplicate_positional_arguments() {
    let mut vm = fresh();
    let k = make_function(&mut vm, &function_unit("k", &["a", "b", "c"], returning(2)));
    assert_eq!(
        error(invoke(&mut vm, k, &[], &[])),
        "TypeError: k() missing 3 required positional arguments: 'a', 'b', and 'c'"
    );
    assert_eq!(
        error(invoke(&mut vm, k, &[int(1)], &[])),
        "TypeError: k() missing 2 required positional arguments: 'b' and 'c'"
    );
    assert_eq!(
        error(invoke(&mut vm, k, &[int(1), int(2), int(3)], &["b", "a"])),
        "TypeError: k() got multiple values for argument 'a'"
    );
    assert_eq!(
        invoke(&mut vm, k, &[int(1), int(2), int(3)], &["c", "b"]),
        Ok(int(2))
    );

    let mut unit = function_unit("m", &["self", "x"], returning(1));
    unit.qualname = "C.m".into();
    let m = make_function(&mut vm, &unit);
    assert_eq!(
        error(invoke(&mut vm, m, &[Value::NONE], &[])),
        "TypeError: C.m() missing 1 required positional argument: 'x'"
    );
    assert_eq!(
        error(invoke(&mut vm, m, &[Value::NONE, int(1), int(2)], &[])),
        "TypeError: C.m() takes 2 positional arguments but 3 were given"
    );
}

#[test]
fn no_parameters_and_keyword_only_parameters() {
    let mut vm = fresh();
    let z = make_function(
        &mut vm,
        &function_unit(
            "z",
            &[],
            vec![Ins::ad(Op::ENTER, 0, 0), Ins::ad(Op::RETURN_NONE, 0, 0)],
        ),
    );
    assert_eq!(invoke(&mut vm, z, &[], &[]), Ok(Value::NONE));
    assert_eq!(
        error(invoke(&mut vm, z, &[int(1)], &[])),
        "TypeError: z() takes 0 positional arguments but 1 was given"
    );
    assert_eq!(
        error(invoke(&mut vm, z, &[int(1)], &["x"])),
        "TypeError: z() got an unexpected keyword argument 'x'"
    );

    let mut unit = function_unit("y", &["a", "b", "c"], returning(0));
    unit.argcount = 0;
    unit.kwonly = 3;
    let y = make_function(&mut vm, &unit);
    assert_eq!(
        error(invoke(&mut vm, y, &[], &[])),
        "TypeError: y() missing 3 required keyword-only arguments: 'a', 'b', and 'c'"
    );
    assert_eq!(
        error(invoke(&mut vm, y, &[int(1), int(1)], &["a"])),
        "TypeError: y() takes 0 positional arguments but 1 positional argument (and 1 keyword-only argument) were given"
    );
    assert_eq!(
        invoke(&mut vm, y, &[int(7), int(8), int(9)], &["c", "b", "a"]),
        Ok(int(9))
    );
}

#[test]
fn star_args_collects_the_excess() {
    let mut vm = start(config(Driver::Threaded, false, true));
    let mut unit = function_unit("v", &["a", "rest"], returning(1));
    unit.argcount = 1;
    unit.flags |= CodeFlags::VARARGS;
    let v = make_function(&mut vm, &unit);
    let rest = invoke(&mut vm, v, &[int(1), int(2), int(3)], &[]).expect("binds");
    let rest = Gc::<Tuple>::exact(rest).expect("*rest is a tuple");
    assert_eq!(tuple::len(rest), 2);
    assert_eq!(
        (tuple::item(rest, 0), tuple::item(rest, 1)),
        (int(2), int(3))
    );
    let empty = invoke(&mut vm, v, &[int(1)], &[]).expect("binds");
    assert_eq!(tuple::len(Gc::<Tuple>::exact(empty).expect("tuple")), 0);
    vm.rt.heap().verify().expect("heap verifies");
}

/// Calls `callee(*(), **keywords)` through `CALL_EX`'s slow path, with the window right above
/// the bottom frame.
fn call_ex(vm: &mut VmThread, callee: Value, keywords: Value) -> Result<Value, String> {
    let empty = tuple::from_slice(&mut vm.rt, &[]).expect("tuple");
    // SAFETY: the bottom frame's top is its base, so a window one header above it, with its
    // two packs, is inside the stack and above every live frame.
    let window = unsafe { vm.rt.th.base.add(FRAME_HEADER_SLOTS) };
    // SAFETY: as above.
    unsafe {
        window.offset(FUNC_SLOT).write(callee);
        window.write(empty);
        window.add(1).write(keywords);
    }
    let th = vm.thread_ptr();
    // SAFETY: the thread is idle with the bottom frame published; the window is set up.
    let result = Value::from_bits(unsafe { call_ex_slow(th, window) });
    if result == Value::ERR {
        Err(describe_pending(vm))
    } else {
        Ok(result)
    }
}

/// Recorded from the oracle:
///
/// ```python
/// def f(**k): pass
/// class C: pass
/// f(**{1: 2})     # TypeError: keywords must be strings
/// dict(**{1: 2})  # TypeError: keywords must be strings
/// C(**{1: 2})     # TypeError: C() takes no arguments
/// ```
#[test]
fn keyword_pack_keys_must_be_strings() {
    let mut vm = start(config(Driver::Match, false, true));
    let mut unit = function_unit("f", &["k"], returning(0));
    unit.argcount = 0;
    unit.flags |= CodeFlags::VARKEYWORDS;
    let f = make_function(&mut vm, &unit);
    let keywords = dict::new(&mut vm.rt).expect("dict");
    dict::setitem(
        &mut vm.rt,
        Gc::<Dict>::exact(keywords).expect("dict"),
        int(1),
        int(2),
    )
    .expect("setitem");
    let callee = f.value(&vm.rt);
    assert_eq!(
        call_ex(&mut vm, callee, keywords),
        Err("TypeError: keywords must be strings".to_owned())
    );
    let dict_type = vm.rt.ty(BuiltinType::Dict).value(&vm.rt);
    assert_eq!(
        call_ex(&mut vm, dict_type, keywords),
        Err("TypeError: keywords must be strings".to_owned())
    );
    let name = string::from_str(&mut vm.rt, "C").expect("str");
    let bases = tuple::from_slice(&mut vm.rt, &[]).expect("tuple");
    let namespace = dict::new(&mut vm.rt).expect("dict");
    let type_type = vm.rt.ty(BuiltinType::Type).value(&vm.rt);
    let class = call::call_value(&mut vm, type_type, &[name, bases, namespace], Value::NONE)
        .unwrap_or_else(|_| panic!("class creation failed: {}", describe_pending(&mut vm)));
    assert_eq!(
        call_ex(&mut vm, class, keywords),
        Err("TypeError: C() takes no arguments".to_owned())
    );
}

/// `__build_class__`'s entry, recorded from the oracle:
///
/// ```python
/// __build_class__(lambda x: None, 'C')
/// # TypeError: <lambda>() missing 1 required positional argument: 'x'
/// ```
///
/// An optimized body with no parameters runs normally; a module-style body gets the mapping
/// in slot 0.
#[test]
fn run_with_locals_binds_zero_arguments() {
    let mut vm = start(config(Driver::Threaded, false, true));
    let namespace = dict::new(&mut vm.rt).expect("dict");
    let lambda = make_function(&mut vm, &function_unit("<lambda>", &["x"], returning(0)));
    assert!(run_with_locals(&mut vm, lambda, namespace).is_err());
    assert_eq!(
        describe_pending(&mut vm),
        "TypeError: <lambda>() missing 1 required positional argument: 'x'"
    );
    let optimized = make_function(
        &mut vm,
        &function_unit(
            "body",
            &[],
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::LOAD_SMALLINT, 0, 5),
                Ins::ad(Op::RETURN, 0, 0),
            ],
        ),
    );
    assert!(matches!(
        run_with_locals(&mut vm, optimized, namespace),
        Ok(value) if value == int(5)
    ));
    let mut unit = function_unit("<module>", &[".locals"], returning(0));
    unit.argcount = 0;
    unit.flags = CodeFlags::empty();
    let module_body = make_function(&mut vm, &unit);
    assert!(matches!(
        run_with_locals(&mut vm, module_body, namespace),
        Ok(value) if value == namespace
    ));
    vm.rt.heap().verify().expect("heap verifies");
}

/// A top-level-await module, recorded from the oracle:
///
/// ```python
/// code = compile("x = 1\ny = await A()", "<s>", "exec", flags=ast.PyCF_ALLOW_TOP_LEVEL_AWAIT)
/// c = eval(code, ns)   # a coroutine; nothing ran ('x' not in ns)
/// c.send(None)         # runs the module up to the await
/// ```
///
/// Its code is a coroutine without `OPTIMIZED`: slot 0 is the coroutine, slot 1 the locals
/// mapping; this body returns slot 1.
#[test]
fn run_with_locals_creates_a_top_level_await_coroutine() {
    let mut vm = start(config(Driver::Threaded, false, true));
    let namespace = dict::new(&mut vm.rt).expect("dict");
    let mut unit = function_unit(
        "<module>",
        &[".coroutine", ".locals"],
        vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::ad(Op::RESUME, 2, 0),
            Ins::ad(Op::RETURN, 1, 0),
        ],
    );
    unit.argcount = 0;
    unit.flags = CodeFlags::COROUTINE;
    let body = make_function(&mut vm, &unit);
    assert_eq!(body.code().param_base(), 2);
    assert_eq!(body.code().locals_slot(), Some(1));
    let object = run_with_locals(&mut vm, body, namespace).expect("creates the coroutine");
    let coroutine = AnyGen::downcast(object).expect("a coroutine");
    assert_eq!(coroutine.kind(), GenKind::Coroutine);
    assert_eq!(coroutine.state(), GenState::Created);
    // SAFETY: the image holds the code's frame size.
    let (slot0, slot1) = unsafe { (coroutine.slots().read(), coroutine.slots().add(1).read()) };
    assert_eq!((slot0, slot1), (object, namespace));
    assert_eq!(
        generator::send(&mut vm, coroutine, Value::NONE),
        Ok(Sent::Returned(namespace))
    );
    let optimized = make_function(&mut vm, &function_unit("f", &[], returning(0)));
    assert_eq!(optimized.code().locals_slot(), None);
    vm.rt.heap().verify().expect("heap verifies");
}
