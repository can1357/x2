//! `LOAD_SUPER_ATTR` and `LOAD_SUPER_METHOD`: `super().name` and `super(C, obj).name` without
//! a `super` object (CPython 3.14's `LOAD_SUPER_ATTR`).
//!
//! The compiler stages `super`, the class and the object in a three-slot window: `super()`
//! loads the global `super`, the `__class__` cell and the first argument; `super(C, obj)`
//! loads `super`, `C` and `obj`. When the loaded `super` is the builtin type and the class is a
//! type, the handler checks the object and looks the name up in the MRO after the class
//! (`descr::super_lookup`, CPython's `_PySuper_Lookup`); a method comes back as the F6 pair
//! (function, object) with no bound method. Otherwise it does what CPython's unspecialised
//! instruction does: calls the loaded `super` (with no arguments for `super()`, whose
//! frame-aware `__init__` then reads the running frame, or with the two operands) and takes
//! the attribute of the result, with no receiver.
//!
//! CPython specialises the instruction after its first execution, and the two paths differ in
//! one case: an object that is `None` makes an unbound `super` on the generic path (so the
//! name is looked up on the `super` object itself) but is rejected by the check on the
//! specialised one. The site's `AttrCache::index`, unused otherwise for these opcodes, records
//! that the instruction ran, so the first execution with `None` takes the generic path, as in
//! CPython, independent of the quickening mode.
#![expect(
    non_snake_case,
    reason = "handler bodies are named after their opcodes"
)]

use core::ptr;

use abi::{Ctl, St, Thread, Value};
use objects::string::Str;
use objects::{BuiltinType, Gc, PyResult, Rt, Type, attribute, call, descr};

use crate::code::{AttrCache, attr_site};
use crate::operand::Operands;
use crate::slow::slow;

/// `LOAD_SUPER_ATTR A, B, C + X:flags`: `R[A]` = attribute `attr[C]` of `super(…)` over the
/// window `R[B..B+3]` (`super`, class, object); X 1 for the two-argument form.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LOAD_SUPER_ATTR(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: the verified X word follows the core word; C is a verified attribute site.
    let (two, site) = unsafe { (st.fetch().bits() != 0, attr_site(st, o.c())) };
    let window = st.base.wrapping_add(o.b());
    let value = slow!(st, o, super_attr(st.th, window, site, two, ptr::null_mut()));
    // SAFETY: A is a verified register, written only on success (H2).
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

/// `LOAD_SUPER_METHOD A, B, C + X:flags`: as [`LOAD_SUPER_ATTR`] for a method call (F6): the
/// callable to `R[A]`, the object (an unbound method's receiver) or `NoSelf` to `R[A+2]`.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LOAD_SUPER_METHOD(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: the verified X word follows the core word; C is a verified attribute site.
    let (two, site) = unsafe { (st.fetch().bits() != 0, attr_site(st, o.c())) };
    let window = st.base.wrapping_add(o.b());
    let receiver = st.base.wrapping_add(o.a() + 2);
    let value = slow!(st, o, super_attr(st.th, window, site, two, receiver));
    // SAFETY: A is a verified register of the method window, written only on success (H2);
    // the slow path wrote the receiver slot.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

/// The lookup of both opcodes: the attribute (`ERR` when raised) and, for the method form
/// (`receiver` not null), the receiver or `NoSelf` written to `receiver` on success.
///
/// # Safety
/// The running frame and PC are published; `window` is the instruction's verified
/// three-slot window and `receiver` null or its verified method slot; `site` is the
/// instruction's attribute site.
#[cold]
#[inline(never)]
unsafe extern "C" fn super_attr(
    th: *mut Thread,
    window: *const Value,
    site: *mut AttrCache,
    two: bool,
    receiver: *mut Value,
) -> u64 {
    // SAFETY: slow! published the running thread and no other mutable Rt borrow exists.
    let rt = unsafe { Rt::from_thread(th) };
    // SAFETY: the window's three slots belong to the published frame.
    let operands = unsafe { [window.read(), window.add(1).read(), window.add(2).read()] };
    // SAFETY: the record belongs to this instruction; its name is immutable and `index` is
    // these opcodes' own warm-up flag (module docs). Nothing else holds a reference into it.
    let (name, warm) = unsafe {
        let warm = (*site).index != 0;
        (*site).index = 1;
        ((*site).name, warm)
    };
    match lookup(rt, operands, name, two, warm, !receiver.is_null()) {
        Ok((value, self_value)) => {
            if !receiver.is_null() {
                // SAFETY: caller contract: the verified F6 receiver slot.
                unsafe { receiver.write(self_value) };
            }
            value.to_bits()
        }
        Err(_) => Value::ERR.to_bits(),
    }
}

/// `super(…).name` for the staged `[super, class, object]`: the attribute and the receiver
/// (`NoSelf` unless `method` found a plain method for an instance).
fn lookup(
    rt: &mut Rt,
    [callable, class, object]: [Value; 3],
    name: Value,
    two: bool,
    warm: bool,
    method: bool,
) -> PyResult<(Value, Value)> {
    if callable == rt.ty(BuiltinType::Super).value(rt)
        && let Some(class) = Gc::<Type>::downcast(class)
        && (warm || !object.is_none())
    {
        let name = Gc::<Str>::downcast(name).expect("attribute site names are str");
        return descr::super_lookup(rt, class, object, name, method);
    }
    // CPython's unspecialised instruction: `super()` gets no arguments (its `__init__` reads
    // the running frame), `super(C, obj)` its two.
    let operands = [class, object];
    let args: &[Value] = if two { &operands } else { &[] };
    let proxy = call::call(rt, callable, args, Value::NONE)?;
    attribute::getattr(rt, proxy, name).map(|value| (value, Value::NO_SELF))
}
