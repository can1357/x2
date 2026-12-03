//! Class private elements. Each class evaluation makes a private environment (a brand) for
//! its instance names and another for its static names. A receiver holds one element per
//! name in declaration order (the compiler resolves each reference to its slot): a field's
//! value, a method's function or an accessor's descriptor, or [`ABSENT`] before the element
//! is added.
//!
//! **Own fields.** Once its class exists, an instance environment is bound to it
//! (`JsPrivateOp::Bind`): the class's layout gains one hidden trailing field per name
//! (`typeops::reserve_private_fields`), and every `Instance` of the class or of a subclass
//! keeps its elements there, at the same indices. No descriptor names these fields, so
//! reflection, enumeration and proxies never see them, and a frozen or non-extensible
//! instance still takes new elements. An element is present exactly when its field is not
//! [`ABSENT`], which is the brand check; interpreted, baseline and compiled code read and
//! write the fields with the guards public instance fields use.
//!
//! **Records.** Every other receiver (a static environment's class, an object a base
//! constructor returned, an array, a proxy, an instance whose class could not be bound)
//! keeps its elements in a record, a private table the brand maps it to by identity and
//! weakly. Neither ordinary property lookup nor Proxy traps participate in either protocol,
//! so any object can carry elements. Whether a receiver uses fields depends on its type
//! alone, so it never mixes the two.

use core::cell::Cell;
use core::sync::atomic::{AtomicUsize, Ordering};
use abi::Value;
use compiler::opflags::JsPrivateOp;
use gc::Tracer;
use objects::instance::{self, Instance};
use objects::native::{self, NativeObject};
use objects::string::Str;
use objects::tuple::{self, Tuple};
use objects::{BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, typeops};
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
    // The last descriptors defined per slot, a half pair (one function) and a full one:
    // a class evaluation installs the same immutable pair on every instance.
    accessors: Box<[[Cell<Value>; 2]]>,
    /// The class whose instances (and its subclasses') keep this environment's elements in
    /// fields of their own ([`own_fields`]); `None` until `JsPrivateOp::Bind`, and for static
    /// environments and classes whose layout could not take the fields.
    owner: Cell<Option<Gc<Type>>>,
    /// The field holding slot 0 in `owner`'s instances.
    first: Cell<u32>,
}

/// Where compiled code finds a private environment's own-field binding ([`own_fields`]) in
/// its object, for a field access that needs no call: a brand's payload follows its
/// [`native::Native`] head.
#[derive(Clone, Copy, Debug)]
pub struct BrandLayout {
    /// The operations word ([`native::Native::OPERATIONS_OFFSET`]) of every brand object.
    pub operations: usize,
    /// Byte offset of the class bound to the brand (a type pointer, null while unbound).
    pub owner: usize,
    /// Byte offset of the `u32` index of the field holding element 0 in the bound class's
    /// instances (after their inline values).
    pub first: usize,
}

const _: () = assert!(align_of::<Brand>() <= align_of::<native::Native>(), "a brand's payload directly follows its head");

/// The [`BrandLayout`] of this process's brand objects. Its operations word is the one
/// live brands carry ([`BRAND_OPERATIONS`]), zero (no object's word) before the first.
pub fn brand_layout() -> BrandLayout {
    let payload = size_of::<native::Native>();
    BrandLayout {
        operations: BRAND_OPERATIONS.load(Ordering::Relaxed),
        owner: payload + core::mem::offset_of!(Brand, owner),
        first: payload + core::mem::offset_of!(Brand, first),
    }
}

// SAFETY: all outgoing references are traced; the table itself has weak keys.
unsafe impl NativeObject for Brand {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.names);
        tracer.value(self.entries);
        if let Some(owner) = self.owner.get() {
            tracer.object(owner.as_ptr());
        }
        for accessor in self.accessors.iter().flatten() {
            tracer.value(accessor.get());
        }
    }

    fn external_bytes(&self) -> usize {
        size_of_val(self.accessors.as_ref())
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

/// The operations table of the brands [`call`] has made, zero before the first. The table's
/// address is not a link-time constant every use agrees on, so the one place that makes
/// brands records the address its objects carry.
static BRAND_OPERATIONS: AtomicUsize = AtomicUsize::new(0);

/// The operations word of the native object `value`.
///
/// # Safety
/// `value` is a live `Native`.
#[inline(always)]
unsafe fn operations_of(value: &Value) -> usize {
    // SAFETY: caller contract; the word sits at this offset of every `Native`.
    unsafe { value.as_ptr::<u8>().add(native::Native::OPERATIONS_OFFSET).cast::<usize>().read() }
}

/// The brand a private access names with `token`, by the identity of its operations table
/// before the payload type's 128-bit id ([`native::get`]): the inline reads and writes run
/// this once per `#member` access.
#[inline(always)]
fn brand_of(token: &Value) -> Option<&Brand> {
    if Gc::<native::Native>::downcast(*token).is_some() {
        // SAFETY: a live `Native`.
        let operations = unsafe { operations_of(token) };
        if operations != 0 && operations == BRAND_OPERATIONS.load(Ordering::Relaxed) {
            // SAFETY: a published table means an initialized payload, and this one is the
            // table of a `Brand`: a table holds its payload type's id, so no other payload
            // type shares it.
            return Some(unsafe { native::get_unchecked::<Brand>(token) });
        }
    }
    native::get::<Brand>(token)
}

/// The field holding slot 0 of `brand`'s elements in `obj` when `obj` keeps them in fields
/// of its own: an `Instance` of the class the brand is bound to or of one of its subclasses,
/// whose layouts extend the class's. Every other receiver keeps them in a record.
#[inline(always)]
fn own_fields(brand: &Brand, obj: Value) -> Option<u32> {
    let owner = brand.owner.get()?;
    let instance = Gc::<Instance>::downcast(obj)?;
    let ty = instance.ty();
    let mut class = ty;
    while class != owner {
        class = class.base.get()?;
    }
    let first = brand.first.get();
    // The bound class's layout has the fields; a subclass's extends it. Checked anyway:
    // the fields are read without a bounds check.
    (first as usize + brand.accessors.len() <= instance::trailing_fields(ty.layout())).then_some(first)
}

/// The record of `obj` in `brand`, if it has one. Only objects have records.
#[inline(always)]
fn record(brand: &Brand, obj: Value) -> Option<Gc<Tuple>> {
    // SAFETY: a brand's `entries` is the table `new_sparse_map` made for it.
    Gc::<Tuple>::exact(unsafe { weak_collections::get_unchecked(brand.entries, obj) }?)
}

/// The element at `slot` of `obj` in `brand`, if `obj` has it.
#[inline(always)]
fn element(brand: &Brand, obj: Value, slot: usize) -> Option<Value> {
    if slot >= brand.accessors.len() {
        return None;
    }
    let value = match own_fields(brand, obj) {
        // SAFETY: `own_fields` checked that the instance has every field of the brand.
        Some(first) => unsafe { instance::field_unchecked(obj, first + slot as u32) },
        None => tuple::item_at(record(brand, obj)?, slot)?,
    };
    (value != ABSENT).then_some(value)
}

/// Stores `value` as the element at `slot` (below the brand's slot count) of `obj` in the
/// brand `token`, in its field or in its record, made when `obj` has none.
fn put(rt: &mut Rt, token: Value, obj: Value, slot: usize, value: Value) -> PyResult<()> {
    let brand = native::get::<Brand>(&token).expect("a private brand");
    if let Some(first) = own_fields(brand, obj) {
        instance::set_field(rt, obj, first + slot as u32, value);
        return Ok(());
    }
    let record = record_or_new(rt, token, obj)?;
    tuple::set_private_item(rt, record, slot, value);
    Ok(())
}

/// The record of `obj` in the brand `token`, made empty when `obj` has none.
fn record_or_new(rt: &mut Rt, token: Value, obj: Value) -> PyResult<Gc<Tuple>> {
    let brand = native::get::<Brand>(&token).expect("a private brand");
    if let Some(record) = record(brand, obj) {
        return Ok(record);
    }
    let record = tuple::new_filled_private_table(rt, brand.accessors.len(), ABSENT)?;
    let inserted = weak_collections::trusted_insert(rt, brand.entries, obj, record.value(rt));
    debug_assert!(inserted, "a receiver has one record per brand");
    Ok(record)
}

/// Adds `value` as the element at `slot` of `obj` in the brand `token`; whether `obj` lacked it.
fn add(rt: &mut Rt, token: Value, obj: Value, slot: usize, value: Value) -> PyResult<bool> {
    let brand = native::get::<Brand>(&token).expect("a private brand");
    if element(brand, obj, slot).is_some() {
        return Ok(false);
    }
    put(rt, token, obj, slot, value)?;
    Ok(true)
}

/// The fields of `obj` holding the elements of the brand `token`, when `obj` keeps them in
/// fields of its own: the first field and the number of elements. A trace guards the brand
/// and the receiver's type, then reads and writes the fields as instance fields.
pub fn trace_fields(obj: Value, token: Value) -> Option<(u32, usize)> {
    let brand = native::get::<Brand>(&token)?;
    Some((own_fields(brand, obj)?, brand.accessors.len()))
}

/// Binds the instance environment `token` to the class `class` it was made for, which has no
/// instance yet: its instances and its subclasses' keep the elements in fields of their own.
fn bind(rt: &mut Rt, token: Value, class: Value) {
    let Some(brand) = native::get::<Brand>(&token) else { return };
    let Some(ty) = Gc::<Type>::downcast(class) else { return };
    if brand.owner.get().is_some() {
        return;
    }
    let Ok(count) = u16::try_from(brand.accessors.len()) else { return };
    let Some(first) = typeops::reserve_private_fields(ty, count) else { return };
    if let Some(object) = objects::object_of(token) {
        rt.barrier_object(object);
    }
    brand.owner.set(Some(ty));
    brand.first.set(first);
}

/// For a data field or method of a brand whose only receiver is `obj`, the weak table, the offset of its inline
/// `[receiver, record]` pair, and the element at `slot`, so a trace can read that
/// element in place: present, and no accessor.
pub fn trace_slot(slot: usize, obj: Value, token: Value) -> Option<(Value, i64, Value)> {
    let brand = native::get::<Brand>(&token)?;
    let (offset, record) = weak_collections::single_slot(brand.entries, obj)?;
    let value = tuple::item_at(Gc::<Tuple>::exact(record)?, slot).filter(|value| *value != ABSENT)?;
    Some((brand.entries, offset, value))
}

/// The weak table of the brand `token` holding `obj`'s record among its hashed entries, and
/// the offsets of what a trace's probe of them reads (`weak_collections::hashed_slots`).
pub fn trace_hashed(obj: Value, token: Value) -> Option<(Value, i64, i64)> {
    let brand = native::get::<Brand>(&token)?;
    let (base, shift) = weak_collections::hashed_slots(brand.entries, obj)?;
    Some((brand.entries, base, shift))
}

/// The weak table of the brand `token` holding `obj`'s record, when `obj` has one: a trace
/// guards the brand, then reads elements of the record [`trace_record`] finds.
pub fn trace_table(obj: Value, token: Value) -> Option<Value> {
    let brand = native::get::<Brand>(&token)?;
    record(brand, obj)?;
    Some(brand.entries)
}

/// `obj`'s record in the brand whose table is `table` ([`trace_table`]), or `MISSING`.
/// Every record of a brand holds one element per private name, so a guarded brand bounds
/// the slot; an absent element reads `ABSENT`.
///
/// # Safety
/// `table` is a brand's live table.
#[inline]
pub unsafe fn trace_record(table: Value, obj: Value) -> Value {
    // SAFETY: the caller's table came from a brand's `entries`, a `new_sparse_map` table.
    unsafe { weak_collections::get_unchecked(table, obj) }.unwrap_or(Value::MISSING)
}

/// Checked trace leaf for a private data/method read or brand check (`selector`). An
/// absent field, accessor or non-object receiver declines before raising or calling JS.
#[inline]
pub fn trace_read(selector: i64, obj: Value, token: Value) -> Option<Value> {
    let (op, slot) = JsPrivateOp::decode(selector)?;
    if !matches!(op, JsPrivateOp::GetData | JsPrivateOp::Has) {
        return None;
    }
    let brand = brand_of(&token)?;
    let value = element(brand, obj, slot);
    if op == JsPrivateOp::GetData {
        return value;
    }
    // Only objects have records, so finding the element proves `obj` one.
    if value.is_some() {
        Some(Value::TRUE)
    } else {
        is_js_object(obj).then_some(Value::FALSE)
    }
}

/// Field writes and first declarations only; never invoke an accessor or report a brand
/// error through the trace. The record store supplies the barrier.
fn trace_write(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    let &[selector, object, token, value] = args else { return None };
    if !names.is_none() || !selector.is_int() { return None; }
    let (op, slot) = JsPrivateOp::decode(selector.as_int())?;
    let brand = native::get::<Brand>(&token)?;
    match op {
        JsPrivateOp::SetField => write_field(rt, brand, object, slot, value).then_some(Ok(value)),
        JsPrivateOp::Field | JsPrivateOp::Method if is_js_object(object) => {
            if slot >= brand.accessors.len() || element(brand, object, slot).is_some() {
                return None;
            }
            Some(add(rt, token, object, slot, value).map(|_| Value::UNDEFINED))
        }
        _ => None,
    }
}

/// Stores `value` into the field at `slot` of `obj` in `brand` if `obj` has that field;
/// whether it did.
#[inline]
fn write_field(rt: &Rt, brand: &Brand, obj: Value, slot: usize, value: Value) -> bool {
    if element(brand, obj, slot).is_none() {
        return false;
    }
    if let Some(first) = own_fields(brand, obj) {
        instance::set_field(rt, obj, first + slot as u32, value);
        return true;
    }
    let Some(record) = record(brand, obj) else { return false };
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

/// The interpreter's answer to a cached `js_private` field store or field or method
/// declaration needing no native call: the instruction's result once `value` is stored.
///
/// `args` is the call window (selector, receiver, brand, value). `None` for every other
/// operation, a store to an absent element or a declaration of a present one (both raise),
/// and for a receiver keeping its elements in a record: a heap value (whose store may need
/// the record's write barrier) and a receiver without a record yet (a first declaration
/// makes it). A receiver's own fields take any value behind the instance's barrier.
#[inline]
pub fn quick_write(rt: &Rt, args: &[Value]) -> Option<Value> {
    let &[selector, obj, token, value] = args else { return None };
    if !selector.is_int() { return None; }
    let (op, slot) = JsPrivateOp::decode(selector.as_int())?;
    let brand = brand_of(&token)?;
    if slot >= brand.accessors.len() || !matches!(op, JsPrivateOp::SetField | JsPrivateOp::Field | JsPrivateOp::Method) {
        return None;
    }
    if let Some(first) = own_fields(brand, obj) {
        let field = first + slot as u32;
        // SAFETY: `own_fields` checked that the instance has every field of the brand.
        let present = unsafe { instance::field_unchecked(obj, field) } != ABSENT;
        if present != (op == JsPrivateOp::SetField) { return None; }
        instance::set_field(rt, obj, field, value);
        return Some(if present { value } else { Value::UNDEFINED });
    }
    if value.is_heap() { return None; }
    let record = record(brand, obj)?;
    let present = tuple::item_at(record, slot)? != ABSENT;
    if present != (op == JsPrivateOp::SetField) { return None; }
    tuple::set_private_item(rt, record, slot, value);
    Some(if present { value } else { Value::UNDEFINED })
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
    let (JsPrivateOp::GetAccessor, slot) = JsPrivateOp::decode(selector.as_int())? else { return None };
    let brand = native::get::<Brand>(&token)?;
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
        && let Some((JsPrivateOp::SetField, slot)) = JsPrivateOp::decode(selector.as_int())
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
        let accessors = (0..tuple::len(names)).map(|_| [Cell::new(Value::UNDEFINED), Cell::new(Value::UNDEFINED)]).collect();
        let ty = registered(rt, &BRAND_TYPE)?;
        let entries = weak_collections::new_sparse_map(rt)?;
        let brand = Brand { names: obj, entries, accessors, owner: Cell::new(None), first: Cell::new(0) };
        let token = native::alloc(rt, ty, brand)?;
        // SAFETY: the allocation just published this live `Native`.
        BRAND_OPERATIONS.store(unsafe { operations_of(&token) }, Ordering::Relaxed);
        return Ok(token);
    }
    let token = *args.get(2).ok_or_else(|| rt.raise(Exc::SystemError, "missing private brand"))?;
    let Some(brand) = native::get::<Brand>(&token).filter(|brand| slot < brand.accessors.len()) else {
        return Err(rt.raise(Exc::SystemError, "invalid private brand"));
    };
    if op == JsPrivateOp::Bind {
        bind(rt, token, obj);
        return Ok(Value::UNDEFINED);
    }
    let value = args.get(3).copied().unwrap_or(Value::UNDEFINED);
    if !is_js_object(obj) {
        return Err(type_error(rt, "Private members require an object receiver"));
    }
    // A field or method declaration: one probe and a store, no descriptor.
    if matches!(op, JsPrivateOp::Field | JsPrivateOp::Method) {
        return if add(rt, token, obj, slot, value)? {
            Ok(Value::UNDEFINED)
        } else {
            Err(member_error(rt, token, slot, "is already declared on this object"))
        };
    }
    let missing = |rt: &mut Rt| member_error(rt, token, slot, "is not declared on this object");
    // The field-store fast path already checked for this element.
    if op == JsPrivateOp::SetField {
        return Err(missing(rt));
    }
    let current = element(brand, obj, slot);
    match op {
        JsPrivateOp::Has => Ok(Value::from_bool(current.is_some())),
        JsPrivateOp::GetData => current.ok_or_else(|| missing(rt)),
        JsPrivateOp::GetAccessor | JsPrivateOp::SetAccessor => {
            let element = current.ok_or_else(|| missing(rt))?;
            let descriptor = native::get::<Accessor>(&element)
                .ok_or_else(|| rt.raise(Exc::SystemError, "invalid private accessor"))?;
            if op == JsPrivateOp::GetAccessor {
                if descriptor.get.is_undefined() {
                    return Err(member_error(rt, token, slot, "has no getter"));
                }
                call_this(rt, descriptor.get, obj, &[])
            } else {
                if descriptor.set.is_undefined() {
                    return Err(member_error(rt, token, slot, "has no setter"));
                }
                call_this(rt, descriptor.set, obj, &[value])?;
                Ok(value)
            }
        }
        JsPrivateOp::SetMethod => {
            current.ok_or_else(|| missing(rt))?;
            Err(member_error(rt, token, slot, "is a read-only method"))
        }
        JsPrivateOp::Getter | JsPrivateOp::Setter => {
            let (get, set) = match current {
                Some(value) => {
                    let Some(&Accessor { get, set }) = native::get::<Accessor>(&value) else {
                        return Err(member_error(rt, token, slot, "is already declared on this object"));
                    };
                    (get, set)
                }
                None => (Value::UNDEFINED, Value::UNDEFINED),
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
    let brand = native::get::<Brand>(&token).expect("a private brand");
    let cache = &brand.accessors[slot][usize::from(!data.get.is_undefined() && !data.set.is_undefined())];
    let cached = cache.get();
    if let Some(&Accessor { get, set }) = native::get::<Accessor>(&cached)
        && get == data.get && set == data.set
    {
        put(rt, token, obj, slot, cached)?;
        return Ok(Value::UNDEFINED);
    }
    let ty = registered(rt, &BRAND_TYPE)?;
    abi::rooted(rt, 3, |rt, roots| {
        roots.set(0, obj);
        roots.set(1, token);
        let descriptor = native::alloc(rt, ty, data)?;
        roots.set(2, descriptor);
        put(rt, token, obj, slot, descriptor)?;
        let brand = native::get::<Brand>(&token).expect("a private brand");
        brand.accessors[slot][usize::from(!data.get.is_undefined() && !data.set.is_undefined())].set(descriptor);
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
