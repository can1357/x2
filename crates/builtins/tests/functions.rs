//! Protocol-level builtin regression cases; Python-defined protocol tests need the other VM packages.
//! Runtime budget by design: five Match/non-reenter interpreters; four small native
//! protocol GC-stress tests and one normal-GC audit program (native sys only).
mod support;
use abi::Value;
use objects::{Gc, call, dict, list, string, tuple};
use vm::{Driver, VmThread};

fn invoke(
    vm: &mut VmThread,
    name: &'static str,
    args: &[Value],
    keywords: &[&'static str],
) -> Result<Value, String> {
    let names = support::kw(vm, keywords);
    let key = string::from_str(&mut vm.rt, name).expect("name");
    let namespace = Gc::<dict::Dict>::downcast(vm.builtins()).expect("builtins");
    let function = dict::lookup(&mut vm.rt, namespace, key)
        .expect("lookup")
        .expect("builtin");
    call::call(&mut vm.rt, function, args, names).map_err(|_| support::describe_pending(vm))
}
fn start() -> Box<VmThread> {
    let mut vm = support::start(support::config(Driver::Match, false, true));
    builtins::install(&mut vm).expect("install");
    vm
}
fn audit_program(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<builtin audit test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let function = vm::function::new(vm, code, globals, vm.builtins()).expect("function");
    vm::call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn id_and_breakpoint_audit_payloads_and_error_order() {
    let mut vm = support::start(support::config(Driver::Match, false, false));
    builtins::install(&mut vm).expect("install");
    audit_program(
        &mut vm,
        r#"
import sys
events = []
blocked = None
def audit(event, args):
    if event in ('builtins.id', 'builtins.breakpoint'):
        events.append((event, args))
        if event == blocked:
            raise RuntimeError('blocked')
sys.addaudithook(audit)
obj = object()
identity = id(obj)
assert events == [('builtins.id', (identity,))]
events.clear()
blocked = 'builtins.id'
try:
    id(obj)
except RuntimeError as error:
    assert str(error) == 'blocked'
else:
    assert False
assert events == [('builtins.id', (identity,))]
blocked = None
def hook(*args, **kwargs):
    events.append(('hook', args, kwargs))
    return 'result'
sys.breakpointhook = hook
events.clear()
assert breakpoint(1, marker=2) == 'result'
assert events == [('builtins.breakpoint', (hook,)), ('hook', (1,), {'marker': 2})]
events.clear()
blocked = 'builtins.breakpoint'
try:
    breakpoint()
except RuntimeError as error:
    assert str(error) == 'blocked'
else:
    assert False
assert events == [('builtins.breakpoint', (hook,))]
blocked = None
events.clear()
sys.breakpointhook = None
try:
    breakpoint()
except TypeError as error:
    assert str(error) == "'NoneType' object is not callable"
else:
    assert False
assert events == [('builtins.breakpoint', (None,))]
events.clear()
del sys.breakpointhook
try:
    breakpoint()
except RuntimeError as error:
    assert str(error) == 'lost sys.breakpointhook'
else:
    assert False
assert events == []
"#,
    );
}
#[test]
fn compensated_sum_and_integer_overflow() {
    let mut vm = start();
    let values = list::from_slice(
        &mut vm.rt,
        &[
            Value::from_f64(1e16),
            Value::from_f64(1.0),
            Value::from_f64(-1e16),
        ],
    )
    .expect("list");
    assert_eq!(
        invoke(&mut vm, "sum", &[values], &[]).unwrap().as_f64(),
        1.0
    );
    let a = objects::complex::new(&mut vm.rt, 1e16, 1e16).expect("complex");
    let b = objects::complex::new(&mut vm.rt, 1.0, 1.0).expect("complex");
    let c = objects::complex::new(&mut vm.rt, -1e16, -1e16).expect("complex");
    let values = list::from_slice(&mut vm.rt, &[a, b, c]).expect("list");
    let result = invoke(&mut vm, "sum", &[values], &[]).unwrap();
    assert_eq!(objects::complex::parts(&vm.rt, result), Some((1.0, 1.0)));
    let values = list::from_slice(
        &mut vm.rt,
        &[
            support::int((1 << 46) - 1),
            support::int(1),
            support::int(-1),
        ],
    )
    .expect("list");
    assert_eq!(
        invoke(&mut vm, "sum", &[values], &[]).unwrap(),
        support::int((1 << 46) - 1)
    );
}
#[test]
fn signatures_and_protocol_errors() {
    let mut vm = start();
    assert_eq!(
        invoke(&mut vm, "len", &[support::int(3)], &[]).unwrap_err(),
        "TypeError: object of type 'int' has no len()"
    );
    assert_eq!(
        invoke(&mut vm, "round", &[], &[]).unwrap_err(),
        "TypeError: round() missing required argument 'number' (pos 1)"
    );
    assert_eq!(
        invoke(&mut vm, "pow", &[support::int(2)], &[]).unwrap_err(),
        "TypeError: pow() missing required argument 'exp' (pos 2)"
    );
    let empty = list::from_slice(&mut vm.rt, &[]).expect("list");
    assert_eq!(
        invoke(&mut vm, "max", &[empty], &[]).unwrap_err(),
        "ValueError: max() iterable argument is empty"
    );
    assert_eq!(
        invoke(&mut vm, "min", &[empty, Value::NONE], &["default"]).unwrap(),
        Value::NONE
    );
    assert_eq!(
        invoke(&mut vm, "iter", &[support::int(1), Value::NONE], &[]).unwrap_err(),
        "TypeError: iter(v, w): v must be callable"
    );
}
#[test]
fn keywords_next_default_and_unicode() {
    let mut vm = start();
    assert_eq!(
        invoke(
            &mut vm,
            "pow",
            &[support::int(3), support::int(-1), support::int(11)],
            &["base", "exp", "mod"]
        )
        .unwrap(),
        support::int(4)
    );
    let empty = tuple::from_slice(&mut vm.rt, &[]).expect("tuple");
    let iterator = invoke(&mut vm, "iter", &[empty], &[]).unwrap();
    assert_eq!(
        invoke(&mut vm, "next", &[iterator, support::int(9)], &[]).unwrap(),
        support::int(9)
    );
    let character = invoke(&mut vm, "chr", &[support::int(0xd800)], &[]).unwrap();
    assert_eq!(
        invoke(&mut vm, "ord", &[character], &[]).unwrap(),
        support::int(0xd800)
    );
    let text = string::from_str(&mut vm.rt, "é😀").expect("string");
    assert_eq!(
        invoke(&mut vm, "len", &[text], &[]).unwrap(),
        support::int(2)
    );
}
#[test]
fn isinstance_tuple_short_circuits_and_sorted_copies() {
    let mut vm = start();
    let int_type = vm.rt.ty(objects::BuiltinType::Int).value(&vm.rt);
    let classes = tuple::from_slice(&mut vm.rt, &[int_type, support::int(42)]).expect("tuple");
    assert_eq!(
        invoke(&mut vm, "isinstance", &[support::int(1), classes], &[]).unwrap(),
        Value::TRUE
    );
    let values = list::from_slice(&mut vm.rt, &[support::int(2), support::int(1)]).expect("list");
    let result = invoke(&mut vm, "sorted", &[values, Value::TRUE], &["reverse"]).unwrap();
    assert_eq!(support::repr_of(&mut vm, result), "[2, 1]");
    assert_ne!(result, values);
}
