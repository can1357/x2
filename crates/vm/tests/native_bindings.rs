//! Contracts at the native call window: storage identity, variadic tails and conversion policy.

mod support;

use std::cell::Cell;

use objects::{descr, string};
use vm::Driver;
use vm::binding::{Gc, Rt, Str, Value, native};

thread_local! { static TAIL: Cell<*const Value> = const { Cell::new(core::ptr::null()) }; }

#[native]
fn pick(_: &mut Rt, text: Gc<Str>, tail: &[Value]) -> Gc<Str> {
    TAIL.set(tail.as_ptr());
    text
}

#[test]
fn preserves_string_identity_and_borrows_the_callers_tail() {
    let mut vm = support::start_vm(support::config(Driver::Match, false, false));
    let text = string::from_code_points(&mut vm.rt, &[0xd800, 0, 0x1f600]).expect("string");
    let args = [text, Value::NONE, Value::TRUE];
    for def in [&pick::PY, &pick::JS] {
        TAIL.set(core::ptr::null());
        let result = descr::call_def(&mut vm.rt, def, Value::NONE, &args)
            .expect("arity")
            .expect("call");
        assert_eq!(result, text);
        assert_eq!(TAIL.get(), args[1..].as_ptr());
    }
}

#[native(validate, pure)]
const fn checked(x: u32) -> u32 {
    x
}

#[test]
fn validated_integer_agrees_with_each_languages_numeric_domain() {
    let mut vm = support::start_vm(support::config(Driver::Match, false, false));
    for (def, value, expected) in [
        (&checked::PY, Value::from_f64(3.0), None),
        (&checked::JS, Value::from_f64(3.0), Some(3)),
        (&checked::JS, Value::from_f64(0.5), None),
        (&checked::JS, Value::from_f64(4294967296.0), None),
        (&checked::JS, Value::from_f64(-0.0), Some(0)),
        (&checked::PY, Value::int(-1).unwrap(), None),
        (
            &checked::PY,
            Value::int(i64::from(u32::MAX)).unwrap(),
            Some(i64::from(u32::MAX)),
        ),
    ] {
        let result = descr::call_def(&mut vm.rt, def, Value::NONE, &[value]).expect("arity");
        if let Some(n) = expected {
            assert_eq!(result.expect("valid integer"), Value::int(n).unwrap());
        } else {
            assert!(result.is_err());
            vm.rt.take_exception();
        }
    }
}
