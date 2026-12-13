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
//!
//! With [`SUPER_JS`] (`super.name` in a `JavaScript` class method) the lookup is
//! JavaScript's instead ([`js_lookup`]): the value comes unbound from the JS prototype chain,
//! which reaches the statics a class keeps outside its namespace and the dict prototypes of
//! builtins such as `Array`, and the method form passes the object to every callee that
//! takes `this`.
#![expect(
    non_snake_case,
    reason = "handler bodies are named after their opcodes"
)]

use core::ptr;

use abi::{Ctl, St, Thread, Value};
use compiler::CodeFlags;
use compiler::opflags::{SUPER_JS, SUPER_TWO_ARGS};
use objects::string::Str;
use objects::{BuiltinType, Gc, PyResult, Rt, Type, TypeFlags, attribute, call, descr};

use crate::code::{AttrCache, attr_site};
use crate::function::Function;
use crate::js_runtime;
use crate::operand::Operands;
use crate::slow::slow;

/// `LOAD_SUPER_ATTR A, B, C + X:flags`: `R[A]` = attribute `attr[C]` of `super(…)` over the
/// window `R[B..B+3]` (`super`, class, object); X [`SUPER_TWO_ARGS`] for the two-argument form.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LOAD_SUPER_ATTR(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: the verified X word follows the core word; C is a verified attribute site.
    let (flags, site) = unsafe { (st.fetch().bits(), attr_site(st, o.c())) };
    let window = st.base.wrapping_add(o.b());
    let value = slow!(st, o, super_attr(st.th, window, site, flags, ptr::null_mut()));
    // SAFETY: A is a verified register, written only on success (H2).
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

/// `LOAD_SUPER_METHOD A, B, C + X:flags`: as [`LOAD_SUPER_ATTR`] for a method call (F6): the
/// callable to `R[A]`, the object (an unbound method's receiver) or `NoSelf` to `R[A+2]`;
/// X [`SUPER_JS`] for `JavaScript`'s lookup and receivers (module docs).
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LOAD_SUPER_METHOD(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: the verified X word follows the core word; C is a verified attribute site.
    let (flags, site) = unsafe { (st.fetch().bits(), attr_site(st, o.c())) };
    let window = st.base.wrapping_add(o.b());
    let receiver = st.base.wrapping_add(o.a() + 2);
    let value = slow!(st, o, super_attr(st.th, window, site, flags, receiver));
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
/// instruction's attribute site; `flags` is its verified X word.
#[cold]
#[inline(never)]
unsafe extern "C" fn super_attr(
    th: *mut Thread,
    window: *const Value,
    site: *mut AttrCache,
    flags: u32,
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
    let method = !receiver.is_null();
    let python = flags & SUPER_JS == 0;
    if method && python {
        // SAFETY: the record belongs to this instruction (above).
        if let Some(value) = unsafe { cached_method(rt, &*site, operands) } {
            // SAFETY: caller contract: the verified F6 receiver slot.
            unsafe { receiver.write(operands[2]) };
            return value.to_bits();
        }
    }
    // `super(…)` in a JS derived constructor whose class `Object.setPrototypeOf` gave another
    // parent calls that parent. Never remembered: the answer is not the MRO's.
    let redirected = match Gc::<Type>::downcast(operands[1]) {
        Some(class)
            if python
                && js_runtime::constructor_reparented(rt, class)
                && Gc::<Str>::downcast(name)
                    .is_some_and(|text| objects::string::narrow_units(&text) == Some(b"__init__".as_slice())) =>
        {
            js_runtime::reparented_super_constructor(rt, class, operands[2], method).transpose()
        }
        _ => None,
    };
    if let Some(found) = redirected {
        return match found {
            Ok((value, self_value)) => {
                if method {
                    // SAFETY: caller contract: the verified F6 receiver slot.
                    unsafe { receiver.write(self_value) };
                }
                value.to_bits()
            }
            Err(_) => Value::ERR.to_bits(),
        };
    }
    let found = match Gc::<Type>::downcast(operands[1]) {
        Some(class) if !python => js_lookup(rt, class, operands[2], name, method),
        _ => lookup(rt, operands, name, flags & SUPER_TWO_ARGS != 0, warm, method),
    };
    match found {
        Ok((value, self_value)) => {
            if method {
                // SAFETY: caller contract: the verified F6 receiver slot.
                unsafe { receiver.write(self_value) };
                if python && self_value == operands[2] {
                    // SAFETY: as above; nothing ran since that borrow ended.
                    unsafe { remember_method(rt, &mut *site, operands, value) };
                }
            }
            value.to_bits()
        }
        Err(_) => Value::ERR.to_bits(),
    }
}

/// The method a `LOAD_SUPER_METHOD` site (Python's lookup) remembered for the staged
/// `[super, class, object]`: the builtin `super`, and an object that is no class whose type
/// has the remembered version, a subtype of the class with the remembered version. Those two
/// versions fix the instance check and the MRO the lookup walks, so the method it found
/// (paired with the object) is still the answer; it stays alive in the namespace of a class
/// of that MRO while the object's type keeps its version (`Code::trace` holds it weakly).
fn cached_method(rt: &Rt, site: &AttrCache, [callable, class, object]: [Value; 3]) -> Option<Value> {
    let version = site.type_version;
    (version != 0
        && object.is_obj()
        && Gc::<Type>::downcast(object).is_none()
        && rt.type_of(object).version.get() == version
        && Gc::<Type>::downcast(class).is_some_and(|class| class.version.get() == site.aux_version)
        && callable == rt.ty(BuiltinType::Super).value(rt))
    .then_some(site.cached)
}

/// Remembers `value`, which the lookup paired with the object, for [`cached_method`] when
/// the object's own type (no `__class__` stand-in) passed the instance check.
fn remember_method(rt: &Rt, site: &mut AttrCache, [callable, class, object]: [Value; 3], value: Value) {
    let Some(class) = Gc::<Type>::downcast(class) else { return };
    let object_type = rt.type_of(object);
    let (version, class_version) = (object_type.version.get(), class.version.get());
    if version != 0
        && class_version != 0
        && object.is_obj()
        && Gc::<Type>::downcast(object).is_none()
        && callable == rt.ty(BuiltinType::Super).value(rt)
        && objects::mro::is_subtype(object_type, class)
    {
        site.type_version = version;
        site.aux_version = class_version;
        site.cached = value;
    }
}

/// `super.name` in a method of the JS class `class` with `this` = `object`: the class body
/// method Python's MRO already answers ([`js_runtime::super_method`]), else the JS chain's
/// value ([`js_runtime::super_get`]), unbound. For the method form `object` is the receiver
/// of a callee that takes `this`: a JS function by its code ([`js_runtime::binds_receiver`]),
/// anything else also when Python would bind it (a method descriptor).
fn js_lookup(rt: &mut Rt, class: Gc<Type>, object: Value, name: Value, method: bool) -> PyResult<(Value, Value)> {
    let text = Gc::<Str>::downcast(name).expect("attribute site names are str");
    let value = match js_runtime::super_method(rt, class, rt.type_of(object), text) {
        Some(found) => found,
        None => js_runtime::super_get(rt, class, object, name)?,
    };
    let takes_this = js_runtime::binds_receiver(value)
        || (Gc::<Function>::exact(value).is_none_or(|f| !f.code().has_flags(CodeFlags::JS))
            && rt.has_type_flags(value, TypeFlags::METHOD_DESCRIPTOR));
    Ok((value, if method && takes_this { object } else { Value::NO_SELF }))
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
