//! Structural patterns and PEP 750 construction (codegen.md §1.5.7–8).
#![expect(
    non_snake_case,
    reason = "handler bodies are named after their opcodes"
)]

use abi::{Ctl, St, Thread, Value};
use objects::dict::Dict;
use objects::tuple::Tuple;
use objects::{
    BuiltinType, Exc, Gc, Name, PyResult, Rt, Type, TypeFlags, attribute, call, container, dict,
    instance, int, mro, repr, to_abi, tuple,
};

use crate::operand::Operands;
use crate::slow::slow;
use crate::{code, scratch, template};

/// `MATCH_SEQUENCE`: checks the inherited/ABC-managed sequence flag.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn MATCH_SEQUENCE(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: handler-body contract.
    unsafe { pattern_flag(st, o, TypeFlags::SEQUENCE) }
}

/// `MATCH_MAPPING`: checks the inherited/ABC-managed mapping flag.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn MATCH_MAPPING(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: handler-body contract.
    unsafe { pattern_flag(st, o, TypeFlags::MAPPING) }
}

#[inline(always)]
unsafe fn pattern_flag(st: &mut St, o: impl Operands, flag: TypeFlags) -> Ctl {
    // SAFETY: the driver owns this thread and D and A are verified registers.
    unsafe {
        let value = st.r(o.d());
        // Immediate numbers and singletons cannot have either pattern protocol.
        let result = value.is_heap() && Rt::from_thread_ref(st.th).has_type_flags(value, flag);
        st.w(o.a(), Value::from_bool(result));
    }
    Ctl::Next
}

/// `GET_LEN`: the Python length protocol, returning an exact int.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn GET_LEN(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: D is a verified register.
    let subject = unsafe { st.r(o.d()) };
    let result = slow!(st, o, get_len(st.th, subject));
    // SAFETY: A is a verified register; the operation succeeded.
    unsafe { st.w(o.a(), result) };
    Ctl::Next
}

/// `MATCH_KEYS`: obtains the tuple of matched values, or `None` on a miss.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn MATCH_KEYS(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: B and C are verified registers.
    let (subject, keys) = unsafe { (st.r(o.b()), st.r(o.c())) };
    let result = slow!(st, o, match_keys(st.th, subject, keys));
    // SAFETY: A is a verified register; no output is written on failure.
    unsafe { st.w(o.a(), result) };
    Ctl::Next
}

/// `MATCH_CLASS`: instance check followed by positional and keyword attribute patterns.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn MATCH_CLASS(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: operands and the X constant index are verified.
    let (subject, class, spec) = unsafe {
        let index = st.fetch().bits() as usize;
        (st.r(o.b()), st.r(o.c()), st.k(index))
    };
    let result = slow!(st, o, match_class(st.th, subject, class, spec));
    // SAFETY: A is a verified register; the operation succeeded.
    unsafe { st.w(o.a(), result) };
    Ctl::Next
}

/// `BUILD_INTERPOLATION`: stores the value and source metadata without conversion.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn BUILD_INTERPOLATION(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: the three input slots exist (verified window).
    let (value, expression, spec) = unsafe { (st.r(o.b()), st.r(o.b() + 1), st.r(o.b() + 2)) };
    let result = slow!(st, o, interpolation(st.th, value, expression, o.c(), spec));
    // SAFETY: A is a verified register.
    unsafe { st.w(o.a(), result) };
    Ctl::Next
}

/// `BUILD_TEMPLATE`: interleaves the constant strings and interpolation window.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn BUILD_TEMPLATE(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: X indexes a verified constant and B starts a C-element window.
    let strings = unsafe {
        let index = st.fetch().bits() as usize;
        st.k(index)
    };
    let items = st.base.wrapping_add(o.b());
    let result = slow!(st, o, build_template(st.th, strings, items, o.c()));
    // SAFETY: A is a verified register.
    unsafe { st.w(o.a(), result) };
    Ctl::Next
}

/// The out-of-line Python length protocol.
///
/// # Safety
/// `th` is the running thread with PC and BASE published.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn get_len(th: *mut Thread, subject: Value) -> u64 {
    // SAFETY: slow! published the running thread.
    let rt = unsafe { Rt::from_thread(th) };
    to_abi(container::len(rt, subject).and_then(|n| int::from_i64(rt, n as i64)))
}

/// The two-argument `get` protocol for mapping patterns.
///
/// # Safety
/// `th` is published and `keys` is the verified key tuple.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn match_keys(th: *mut Thread, subject: Value, keys: Value) -> u64 {
    // SAFETY: slow! published the running thread.
    let rt = unsafe { Rt::from_thread(th) };
    to_abi(keys_impl(rt, subject, keys))
}

fn keys_impl(rt: &mut Rt, subject: Value, keys: Value) -> PyResult<Value> {
    let keys = Gc::<Tuple>::downcast(keys).expect("MATCH_KEYS keys are a tuple");
    let count = tuple::len(keys);
    if count == 0 {
        return Ok(rt.shared().consts.empty_tuple);
    }
    let seen = dict::new(rt)?;
    let seen = Gc::<Dict>::exact(seen).expect("new dict");
    let sentinel = instance::new(rt, rt.ty(BuiltinType::Object))?;
    let get_name = objects::intern::intern_static(rt, "get")?;
    let get = attribute::getattr(rt, subject, get_name)?;
    scratch::rooted(rt, count, |rt, values| {
        for (index, slot) in values.cells().iter().enumerate() {
            let key = tuple::item(keys, index);
            if dict::contains(rt, seen, key)? {
                let text = repr::repr(rt, key)?;
                let text = Gc::<objects::string::Str>::downcast(text).expect("repr is str");
                return Err(rt.raise(
                    Exc::ValueError,
                    format_args!("mapping pattern checks duplicate key ({})", *text),
                ));
            }
            dict::setitem(rt, seen, key, Value::NONE)?;
            let value = call::call(rt, get, &[key, sentinel], Value::NONE)?;
            if value == sentinel {
                return Ok(Value::NONE);
            }
            slot.set(value);
        }
        tuple::from_slice(rt, values)
    })
}

/// Class-pattern instance checking and attribute extraction.
///
/// # Safety
/// `th` is published and `spec` is a verified class-pattern constant.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn match_class(
    th: *mut Thread,
    subject: Value,
    class: Value,
    spec: Value,
) -> u64 {
    // SAFETY: slow! published the running thread.
    let rt = unsafe { Rt::from_thread(th) };
    to_abi(class_impl(rt, subject, class, spec))
}

fn matches_self(rt: &Rt, class: Gc<Type>) -> bool {
    // The objects API has no MATCH_SELF flag; its equivalent is inherited from these bases.
    [
        BuiltinType::Bool,
        BuiltinType::ByteArray,
        BuiltinType::Bytes,
        BuiltinType::Dict,
        BuiltinType::Float,
        BuiltinType::FrozenDict,
        BuiltinType::FrozenSet,
        BuiltinType::Int,
        BuiltinType::List,
        BuiltinType::Set,
        BuiltinType::Str,
        BuiltinType::Tuple,
    ]
    .into_iter()
    .any(|base| mro::is_subtype(class, rt.ty(base)))
}

fn class_impl(rt: &mut Rt, subject: Value, class: Value, spec: Value) -> PyResult<Value> {
    let Some(ty) = Gc::<Type>::downcast(class) else {
        return Err(rt.raise(Exc::TypeError, "called match pattern must be a class"));
    };
    if !objects::typeops::isinstance(rt, subject, class)? {
        return Ok(Value::NONE);
    }
    let (positional, keywords) = code::class_pattern(spec);
    let keywords = Gc::<Tuple>::exact(keywords).expect("class keywords are a tuple");
    let mut args = None;
    let mut self_match = false;
    if positional != 0 {
        let name = rt.name(Name::MatchArgs);
        match attribute::getattr_opt(rt, class, name)? {
            Some(value) => {
                let Some(names) = Gc::<Tuple>::exact(value) else {
                    return Err(rt.raise(
                        Exc::TypeError,
                        format_args!(
                            "{}.__match_args__ must be a tuple (got {})",
                            ty.display_name(),
                            rt.type_name(value)
                        ),
                    ));
                };
                args = Some(names);
            }
            None => self_match = matches_self(rt, ty),
        }
        let allowed = args.map_or_else(|| usize::from(self_match), tuple::len);
        if positional > allowed {
            let suffix = if allowed == 1 { "" } else { "s" };
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "{}() accepts {allowed} positional sub-pattern{suffix} ({positional} given)",
                    ty.display_name()
                ),
            ));
        }
    }
    let seen = dict::new(rt)?;
    let seen = Gc::<Dict>::exact(seen).expect("new dict");
    scratch::rooted(rt, positional + tuple::len(keywords), |rt, values| {
        for (index, slot) in values.cells().iter().enumerate() {
            if index < positional && self_match {
                slot.set(subject);
                continue;
            }
            let name = if index < positional {
                let name = tuple::item(args.expect("positional names exist"), index);
                if !rt.is_exact(name, BuiltinType::Str) {
                    return Err(rt.raise(
                        Exc::TypeError,
                        format_args!(
                            "__match_args__ elements must be strings (got {})",
                            rt.type_name(name)
                        ),
                    ));
                }
                name
            } else {
                tuple::item(keywords, index - positional)
            };
            if dict::contains(rt, seen, name)? {
                let text = repr::repr(rt, name)?;
                let text = Gc::<objects::string::Str>::downcast(text).expect("repr is str");
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!(
                        "{}() got multiple sub-patterns for attribute {}",
                        ty.display_name(),
                        *text
                    ),
                ));
            }
            dict::setitem(rt, seen, name, Value::NONE)?;
            let Some(value) = attribute::getattr_opt(rt, subject, name)? else {
                return Ok(Value::NONE);
            };
            slot.set(value);
        }
        tuple::from_slice(rt, values)
    })
}

/// Builds an interpolation with its compiler-validated metadata.
///
/// # Safety
/// `th` is published; expression/spec are strs and conversion is in 0..=3.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn interpolation(
    th: *mut Thread,
    value: Value,
    expression: Value,
    conversion: usize,
    spec: Value,
) -> u64 {
    // SAFETY: slow! published the running thread.
    let rt = unsafe { Rt::from_thread(th) };
    let conversion = if conversion == 0 {
        Value::NONE
    } else {
        rt.shared().consts.latin1_chars[b" sra"[conversion] as usize]
    };
    to_abi(template::new_interpolation(
        rt, value, expression, conversion, spec,
    ))
}

/// Builds a template from its canonical strings and rooted interpolation window.
///
/// # Safety
/// `th` is published; `items` is a readable, rooted `count`-element frame window,
/// and `strings` is the verified tuple of `count + 1` strs.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn build_template(
    th: *mut Thread,
    strings: Value,
    items: *const Value,
    count: usize,
) -> u64 {
    // SAFETY: slow! published the thread and the verified input window remains rooted.
    let rt = unsafe { Rt::from_thread(th) };
    // SAFETY: items points to the verified count-element frame window.
    let items = unsafe { core::slice::from_raw_parts(items, count) };
    to_abi(template::new_template(rt, strings, items))
}
