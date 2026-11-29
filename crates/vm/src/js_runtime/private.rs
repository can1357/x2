//! Class private elements. Each class evaluation makes a private environment (a brand) for
//! its instance names and another for its static names. A brand maps each receiver holding
//! any of its elements, by identity and weakly, to that receiver's record: a private table
//! with one slot per name in declaration order (the compiler resolves each reference to
//! its slot), holding a field's value, a method's function or an accessor's descriptor,
//! or [`ABSENT`] before the element is added. An instance with many private members thus
//! costs one weak entry per class. Neither ordinary property lookup nor Proxy traps
//! participate in this protocol, so any object can carry elements.

use core::cell::Cell;
use abi::Value;
use compiler::opflags::JsPrivateOp;
use gc::Tracer;
use objects::native::{self, NativeObject};
use objects::string::Str;
use objects::tuple::{self, Tuple};
use objects::{BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, typeops};
use compiler::CodeFlags;

use crate::function::Function;

use super::{call_this, is_js_object, registered, rust_text, type_error, vm_of, weak_collections};
use crate::registry::TypeKey;

static BRAND_TYPE: TypeKey = TypeKey::new("js.PrivateBrand");

/// A record slot whose element the receiver does not have (yet).
const ABSENT: Value = Value::UNBOUND;

/// A private environment.
struct Brand {
    /// The tuple of `#name`s by slot, for diagnostics.
    names: Value,
    /// The weak table from receiver to record.
    entries: Value,
    slots: Box<[Slot]>,
}

/// What a brand knows about the name at one slot.
struct Slot {
    // A name has one declaration kind across all receivers. Only an accessor needs a
    // descriptor; method elements store the live function.
    kind: Cell<Option<Kind>>,
    // The last accessor descriptors defined, a half pair (one function) and a full one:
    // a class evaluation installs the same immutable pair on every instance.
    accessors: [Cell<Value>; 2],
}

impl Default for Slot {
    fn default() -> Self {
        Self { kind: Cell::new(None), accessors: [Cell::new(Value::UNDEFINED), Cell::new(Value::UNDEFINED)] }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind { Field, Method, Accessor }

// SAFETY: all outgoing references are traced; the table itself has weak keys.
unsafe impl NativeObject for Brand {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.names);
        tracer.value(self.entries);
        for slot in &self.slots {
            for accessor in &slot.accessors {
                tracer.value(accessor.get());
            }
        }
    }

    fn external_bytes(&self) -> usize {
        size_of_val::<[Slot]>(&self.slots)
    }
}

#[derive(Clone, Copy)]
struct Accessor { get: Value, set: Value }

// SAFETY: all outgoing references are traced.
unsafe impl NativeObject for Accessor {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.get);
        tracer.value(self.set);
    }
}

/// Registers the runtime-only type that carries brands and accessor descriptors.
pub(super) fn install(rt: &mut Rt) -> PyResult<()> {
    let base = rt.ty(BuiltinType::Object);
    let ty = typeops::new_static_type(rt, &typeops::StaticTypeSpec {
        name: "PrivateBrand",
        module: "js",
        doc: None,
        layout: native::layout(0),
        flags: TypeFlags::NONE,
        methods: &[],
    }, &[base])?;
    vm_of(rt).register_type(&BRAND_TYPE, ty);
    Ok(())
}

/// Internal entry point for compiler-issued `JsPrivateOp` calls.
pub(super) static PRIVATE: MethodDef = MethodDef::method(
    "js_private",
    NativeFn::Positional { min: 2, max: 4, f: |rt, _, args| call(rt, args) },
).with_trace(trace_write);

/// Whether `def` is the `js_private` helper's definition.
pub fn is_helper(def: &MethodDef) -> bool {
    core::ptr::eq(def, &PRIVATE)
}

/// The record of `obj` in `brand`, if it has one. Only objects have records.
#[inline(always)]
fn record(brand: &Brand, obj: Value) -> Option<Gc<Tuple>> {
    // SAFETY: a brand's `entries` is the table `new_map` made for it.
    Gc::<Tuple>::exact(unsafe { weak_collections::get_unchecked(brand.entries, obj) }?)
}

/// The element at `slot` of `obj` in `brand`, if `obj` has it.
#[inline(always)]
fn element(brand: &Brand, obj: Value, slot: usize) -> Option<Value> {
    tuple::item_at(record(brand, obj)?, slot).filter(|value| *value != ABSENT)
}

/// The record of `obj` in the brand `token`, made empty when `obj` has none.
fn record_or_new(rt: &mut Rt, token: Value, obj: Value) -> PyResult<Gc<Tuple>> {
    let brand = native::get::<Brand>(&token).expect("a private brand");
    if let Some(record) = record(brand, obj) {
        return Ok(record);
    }
    let record = tuple::new_filled_private_table(rt, brand.slots.len(), ABSENT)?;
    let inserted = weak_collections::trusted_insert(rt, brand.entries, obj, record.value(rt));
    debug_assert!(inserted, "a receiver has one record per brand");
    Ok(record)
}

/// Adds `value` as the element at `slot` of `obj` in the brand `token`; whether `obj` lacked it.
fn add(rt: &mut Rt, token: Value, obj: Value, slot: usize, value: Value) -> PyResult<bool> {
    let record = record_or_new(rt, token, obj)?;
    if tuple::item(record, slot) != ABSENT {
        return Ok(false);
    }
    tuple::set_private_item(rt, record, slot, value);
    Ok(true)
}

/// For a brand whose only receiver is `obj`, the weak table, the offset of its inline
/// `[receiver, record]` pair, and the element at `slot`, so a trace can read that
/// element in place: present, and no accessor.
pub fn trace_slot(slot: usize, obj: Value, token: Value) -> Option<(Value, i64, Value)> {
    let brand = native::get::<Brand>(&token)?;
    if brand.slots.get(slot)?.kind.get() == Some(Kind::Accessor) { return None; }
    let (offset, record) = weak_collections::single_slot(brand.entries, obj)?;
    let value = tuple::item_at(Gc::<Tuple>::exact(record)?, slot).filter(|value| *value != ABSENT)?;
    Some((brand.entries, offset, value))
}

/// Checked trace leaf for a private data/method read or brand check (`selector`). An
/// absent field, accessor or non-object receiver declines before raising or calling JS.
#[inline]
pub fn trace_read(selector: i64, obj: Value, token: Value) -> Option<Value> {
    let (op, slot) = JsPrivateOp::decode(selector)?;
    let brand = native::get::<Brand>(&token)?;
    match op {
        // Only objects have records, so finding the element proves `obj` one.
        JsPrivateOp::Get if brand.slots.get(slot)?.kind.get() != Some(Kind::Accessor) => element(brand, obj, slot),
        JsPrivateOp::Has => match element(brand, obj, slot) {
            Some(_) => Some(Value::TRUE),
            None => is_js_object(obj).then_some(Value::FALSE),
        },
        _ => None,
    }
}

/// Field writes and first declarations only; never invoke an accessor or report a brand
/// error through the trace. The record store supplies the barrier.
fn trace_write(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    let &[selector, object, token, value] = args else { return None };
    if !names.is_none() || !selector.is_int() { return None; }
    let (op, slot) = JsPrivateOp::decode(selector.as_int())?;
    let brand = native::get::<Brand>(&token)?;
    let info = brand.slots.get(slot)?;
    match op {
        JsPrivateOp::Set => write_field(rt, brand, object, slot, value).then_some(Ok(value)),
        JsPrivateOp::Field | JsPrivateOp::Method if is_js_object(object) => {
            let kind = if matches!(op, JsPrivateOp::Field) { Kind::Field } else { Kind::Method };
            if info.kind.get().is_some_and(|old| old != kind) || element(brand, object, slot).is_some() {
                return None;
            }
            info.kind.set(Some(kind));
            Some(add(rt, token, object, slot, value).map(|_| Value::UNDEFINED))
        }
        _ => None,
    }
}

/// Stores `value` into the field at `slot` of `obj` in `brand` if `obj` has that field;
/// whether it did.
#[inline]
fn write_field(rt: &Rt, brand: &Brand, obj: Value, slot: usize, value: Value) -> bool {
    if brand.slots.get(slot).is_none_or(|info| info.kind.get() != Some(Kind::Field)) { return false; }
    let Some(record) = record(brand, obj) else { return false };
    if tuple::item_at(record, slot).is_none_or(|current| current == ABSENT) { return false; }
    tuple::set_private_item(rt, record, slot, value);
    true
}

/// The interpreter's answer to a cached `js_private` read needing no native call.
///
/// `args` is the call window (selector, receiver, brand) of a data field or method read or
/// a brand check. Reads only; `None` for every other operation, an accessor, a missing
/// member or a non-object receiver.
#[inline]
pub fn quick(args: &[Value]) -> Option<Value> {
    let &[selector, obj, token] = args else { return None };
    if !selector.is_int() { return None; }
    trace_read(selector.as_int(), obj, token)
}

/// The getter a cached `js_private` read of a private accessor runs.
///
/// `args` is the call window (selector, receiver, brand). The interpreter enters the frame
/// of this linked JS getter where the native call would call it; the flag says whether it
/// takes the receiver as its one positional argument (a getter that reads `this`) or takes
/// none. Reads only.
pub fn quick_getter(args: &[Value]) -> Option<(Gc<Function>, bool)> {
    let &[selector, obj, token] = args else { return None };
    if !selector.is_int() || !is_js_object(obj) { return None; }
    let (JsPrivateOp::Get, slot) = JsPrivateOp::decode(selector.as_int())? else { return None };
    let brand = native::get::<Brand>(&token)?;
    if brand.slots.get(slot)?.kind.get() != Some(Kind::Accessor) { return None; }
    let descriptor = element(brand, obj, slot)?;
    let function = super::function_props::js_function(native::get::<Accessor>(&descriptor)?.get)?;
    let code = function.code();
    if code.has_flags(CodeFlags::METHOD) {
        (function.receiver_arity() == 1).then_some((function, true))
    } else {
        (!code.has_flags(CodeFlags::JS_THIS) && function.fast_arity() == 0).then_some((function, false))
    }
}

/// The `js_private` body for a cached call window `args` whose arity the call site fixed.
///
/// # Errors
/// As the operation: brand-check `TypeError`s and whatever an accessor raises.
pub fn call(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    // A field write: one probe and a store.
    if let &[selector, obj, token, value] = args
        && selector.is_int()
        && let Some((JsPrivateOp::Set, slot)) = JsPrivateOp::decode(selector.as_int())
        && let Some(brand) = native::get::<Brand>(&token)
        && write_field(rt, brand, obj, slot, value)
    {
        return Ok(value);
    }
    dispatch(rt, args)
}

#[inline(never)]
fn dispatch(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let Some((op, slot)) = args[0].is_int().then(|| JsPrivateOp::decode(args[0].as_int())).flatten() else {
        return Err(rt.raise(Exc::SystemError, "invalid private operation"));
    };
    let obj = args[1];
    if matches!(op, JsPrivateOp::Environment) {
        let Some(names) = Gc::<Tuple>::exact(obj) else {
            return Err(rt.raise(Exc::SystemError, "invalid private names"));
        };
        let slots = (0..tuple::len(names)).map(|_| Slot::default()).collect();
        let ty = registered(rt, &BRAND_TYPE)?;
        let entries = weak_collections::new_map(rt)?;
        return native::alloc(rt, ty, Brand { names: obj, entries, slots });
    }
    let token = *args.get(2).ok_or_else(|| rt.raise(Exc::SystemError, "missing private brand"))?;
    let Some((brand, info)) = native::get::<Brand>(&token).and_then(|brand| Some((brand, brand.slots.get(slot)?))) else {
        return Err(rt.raise(Exc::SystemError, "invalid private brand"));
    };
    let value = args.get(3).copied().unwrap_or(Value::UNDEFINED);
    if !is_js_object(obj) {
        return Err(type_error(rt, "Private members require an object receiver"));
    }
    let defining = match op {
        JsPrivateOp::Field => Some(Kind::Field),
        JsPrivateOp::Method => Some(Kind::Method),
        JsPrivateOp::Getter | JsPrivateOp::Setter => Some(Kind::Accessor),
        _ => None,
    };
    if let Some(kind) = defining {
        match info.kind.get() {
            None => info.kind.set(Some(kind)),
            Some(old) if old != kind => return Err(member_error(rt, token, slot, "has incompatible declarations")),
            Some(_) => {}
        }
    }
    let kind = info.kind.get();
    // A field or method declaration: one probe and a store, no descriptor.
    if matches!(op, JsPrivateOp::Field | JsPrivateOp::Method) {
        return if add(rt, token, obj, slot, value)? {
            Ok(Value::UNDEFINED)
        } else {
            Err(member_error(rt, token, slot, "is already declared on this object"))
        };
    }
    let record = record(brand, obj);
    let current = record.and_then(|record| tuple::item_at(record, slot)).filter(|value| *value != ABSENT);
    let descriptor = if kind == Some(Kind::Accessor) {
        current.and_then(|value| native::get::<Accessor>(&value).copied())
    } else { None };
    match op {
        JsPrivateOp::Has => Ok(Value::from_bool(current.is_some())),
        JsPrivateOp::Get => match descriptor {
            Some(Accessor { get, .. }) if !get.is_undefined() => call_this(rt, get, obj, &[]),
            Some(Accessor { .. }) => Err(member_error(rt, token, slot, "has no getter")),
            None => current.ok_or_else(|| member_error(rt, token, slot, "is not declared on this object")),
        },
        JsPrivateOp::Set => {
            match (descriptor, record) {
                (Some(Accessor { set, .. }), _) if !set.is_undefined() => {
                    call_this(rt, set, obj, &[value])?;
                }
                (Some(Accessor { .. }), _) => return Err(member_error(rt, token, slot, "has no setter")),
                (None, Some(record)) if current.is_some() && kind == Some(Kind::Field) => {
                    tuple::set_private_item(rt, record, slot, value);
                }
                (None, _) if current.is_some() => return Err(member_error(rt, token, slot, "is a read-only method")),
                (None, _) => return Err(member_error(rt, token, slot, "is not declared on this object")),
            }
            Ok(value)
        }
        JsPrivateOp::Getter | JsPrivateOp::Setter => {
            let (get, set) = match descriptor {
                Some(Accessor { get, set }) => (get, set),
                None if current.is_none() => (Value::UNDEFINED, Value::UNDEFINED),
                _ => return Err(member_error(rt, token, slot, "is already declared on this object")),
            };
            let descriptor = match op {
                JsPrivateOp::Getter if get.is_undefined() => Accessor { get: value, set },
                JsPrivateOp::Setter if set.is_undefined() => Accessor { get, set: value },
                _ => return Err(member_error(rt, token, slot, "is already declared on this object")),
            };
            define_descriptor(rt, token, obj, slot, descriptor)
        }
        _ => Err(member_error(rt, token, slot, "is already declared on this object")),
    }
}

/// Installs the accessor pair `data` as the element at `slot` of `obj`, sharing the brand's
/// descriptor of the same pair.
fn define_descriptor(rt: &mut Rt, token: Value, obj: Value, slot: usize, data: Accessor) -> PyResult<Value> {
    let record = record_or_new(rt, token, obj)?;
    let info = &native::get::<Brand>(&token).expect("a private brand").slots[slot];
    let cache = &info.accessors[usize::from(!data.get.is_undefined() && !data.set.is_undefined())];
    let cached = cache.get();
    if let Some(&Accessor { get, set }) = native::get::<Accessor>(&cached)
        && get == data.get && set == data.set
    {
        tuple::set_private_item(rt, record, slot, cached);
        return Ok(Value::UNDEFINED);
    }
    let ty = registered(rt, &BRAND_TYPE)?;
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, record.value(rt));
        let descriptor = native::alloc(rt, ty, data)?;
        roots.set(1, descriptor);
        tuple::set_private_item(rt, record, slot, descriptor);
        cache.set(descriptor);
        if let Some(object) = objects::object_of(token) {
            rt.barrier_object(object);
        }
        Ok(Value::UNDEFINED)
    })
}

fn member_error(rt: &mut Rt, token: Value, slot: usize, why: &str) -> objects::Raised {
    let name = native::get::<Brand>(&token)
        .and_then(|brand| Gc::<Tuple>::exact(brand.names))
        .and_then(|names| tuple::item_at(names, slot))
        .and_then(Gc::<Str>::exact)
        .map_or_default(rust_text);
    type_error(rt, format_args!("Private member {name} {why}"))
}
