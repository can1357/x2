//! `new.target`: how a construct hands its target to the JS function it enters.
//!
//! A JS function reads `new.target` only when its code has `CodeFlags::JS_NEW_TARGET`
//! (`crates/ts` gives it to a constructible function or class constructor whose body, arrows
//! or direct evals name `new.target`). Such a body starts with `JsControl(NewTarget,
//! receiver)` ([`read`]), before parameter defaults can run any code.
//!
//! A construct that enters a function with the flag ([`constructing`]: `new F()`, `super(…)`
//! into a function base, `Reflect.construct`) first *offers* the target in the thread's two
//! construct registers (the function about to be entered and its target), and clears them
//! when the call returns. The entry takes the offer only when it names the running function,
//! so a plain call, and any function the construct reaches before its callee, reads
//! `undefined`. Without an offer, a class constructor's target is the class of its receiver:
//! `new C()` allocates an instance of `C`, and `super(…)` into a JS class passes the instance
//! of the derived class being constructed.
//!
//! Construct paths that enter frames themselves (the interpreter's `JsNewPlan::Function`
//! plans, which the JIT records too) decline functions with the flag, so every construct of
//! one passes through here; class plans need no offer. `docs/contracts/vm.md` (construct
//! frames) states the contract.

use abi::{FUNC_SLOT, Value};
use compiler::CodeFlags;
use objects::typeobj::Type;
use objects::{Gc, PyResult, Rt};

use super::{class_prototype, is_js_object, vm_of};
use crate::frame;
use crate::function::Function;
use crate::registry::StateKey;

/// The function the pending construct is about to enter (unbound: none).
static CALLEE: StateKey = StateKey::new("js.new_target.callee");
/// The `new.target` the pending construct offers [`CALLEE`].
static TARGET: StateKey = StateKey::new("js.new_target.target");

/// Whether `callee` is a JS function whose code reads its `new.target`.
pub(super) fn reads(callee: Value) -> bool {
    Gc::<Function>::exact(callee).is_some_and(|function| function.code().has_flags(CodeFlags::JS_NEW_TARGET))
}

/// Runs `enter`, a call that enters the JS function `callee` as a constructor, offering
/// `target` as its `new.target` when `callee` reads it.
///
/// # Errors
/// What `enter` raises.
pub(super) fn constructing<R>(
    rt: &mut Rt,
    callee: Value,
    target: Value,
    enter: impl FnOnce(&mut Rt) -> PyResult<R>,
) -> PyResult<R> {
    if !reads(callee) {
        return enter(rt);
    }
    let vm = vm_of(rt);
    vm.set_state(&CALLEE, callee);
    vm.set_state(&TARGET, target);
    let result = enter(rt);
    withdraw(rt);
    result
}

/// Clears the construct registers.
fn withdraw(rt: &mut Rt) {
    let vm = vm_of(rt);
    vm.set_state(&CALLEE, Value::UNBOUND);
    vm.set_state(&TARGET, Value::UNBOUND);
}

/// `JsControl(NewTarget, receiver)`, at the entry of a function that reads `new.target`:
/// the target offered to the running function, else the class of `receiver` (a class
/// constructor's `this`; `undefined` otherwise) when it is an instance of a JS class, else
/// `undefined`.
pub(super) fn read(rt: &mut Rt, receiver: Value) -> Value {
    // SAFETY: an intrinsic runs with its caller's complete frame published; the bottom
    // sentinel has a zero function word.
    let function = unsafe { frame::header(rt.thread().base, FUNC_SLOT) };
    let vm = vm_of(rt);
    if function.to_bits() != 0 && vm.state(&CALLEE) == function {
        let target = vm.state(&TARGET);
        withdraw(rt);
        return target;
    }
    of_receiver(rt, receiver)
}

/// The `new.target` of a construct whose receiver `this` is already allocated: its class
/// when that is a JS class, else `undefined`.
pub(super) fn of_receiver(rt: &Rt, this: Value) -> Value {
    if !is_js_object(this) {
        return Value::UNDEFINED;
    }
    let class: Gc<Type> = rt.type_of(this);
    if class_prototype::is_js_class(class) { class.value(rt) } else { Value::UNDEFINED }
}

/// `new ctor(...args)` with a `new.target` other than `ctor` that its receiver does not
/// follow (`Reflect.construct` of a class with a target outside its subclasses): the class's
/// constructor reads `target`.
///
/// # Errors
/// What constructing raises.
pub(super) fn construct_as(rt: &mut Rt, ctor: Value, args: &[Value], target: Value) -> PyResult<Value> {
    match Gc::<Type>::downcast(ctor).and_then(super::js_initializer) {
        Some(init) => {
            let init = init.value(rt);
            constructing(rt, init, target, |rt| super::construct(rt, ctor, args))
        }
        None => super::construct(rt, ctor, args),
    }
}
