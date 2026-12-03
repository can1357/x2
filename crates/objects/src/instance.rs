//! Describes the `Instance` storage family.
//!
//! The `Instance` storage family: objects whose whole state lives in the trailing `Value`
//! fields their type declares (contract §4.4). Instances of `object` and of user classes
//! deriving only from `object`, and the struct-like builtins (`float`, `complex`, `property`,
//! dict views, `callable_iterator`, …) all use it. Instance attributes are reached through
//! `crate::attrs`.
//!
//! The family struct is the header plus the inline-value counts, so every `Instance`-family
//! type has the same `basic_size` (`size_of::<Instance>()`) and differs only in its field
//! count; a subclass instance therefore keeps the field indices of its base.
//!
//! **Inline values** (objects-api §15.1). Instances of ordinary classes carry `capacity`
//! attribute value slots right after the struct, indexed by the class's shared keys
//! (`Type::shared_keys`, managed by `crate::attrs`); the type-declared fields follow them. `live`
//! is the number of usable slots: `capacity`, or 0 once the instance's `__dict__` has been
//! materialised. Objects allocated with `size_of::<Instance>()` have no inline slots.
//!
//! Also here: the types of the four constants that are immediates, `NoneType`,
//! `NotImplementedType`, `ellipsis` and `UndefinedType` (`JavaScript`'s `undefined`).

use core::hint::cold_path;
use core::ptr::{self, NonNull};
use core::slice;

use abi::{GcHeader, ObjKind, Value};
use gc::Tracer;

use crate::error::{Exc, PyResult};
use crate::int;
use crate::layout::{Fields, Gc, HeapObject, fields_offset};
use crate::names::Name;
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::typeobj::{InstanceLayout, MethodDef, NativeFn, Type, TypeFlags};
use crate::typeops;

/// The `Instance` family: a header, `capacity` inline attribute values, then the type's
/// fields.
///
/// The inline-value counts live in the header's type-local `aux` word (they hold no
/// pointer): bits 0–7 `capacity` (inline slots allocated after the header, fixed for the
/// object's lifetime), bits 8–15 `used` (slots `[0, used)` are initialised, each holding a
/// value or `UNBOUND`; `used - 1` is the highest set index, so a new attribute appends at or
/// after it; slots at or above `used` are uninitialised and never read or traced) and bits
/// 16–23 `limit` (inline slots attributes may still use: `capacity`, or 0 once the
/// `__dict__` has been materialised). Bits 24–31 cache the trailing field count plus one,
/// or zero if uncached. Objects allocated by other packages have `aux == 0`: no inline
/// slots and an uncached field count.
#[repr(C)]
pub struct Instance {
    header: GcHeader,
}

const _: () = assert!(size_of::<Instance>().is_multiple_of(size_of::<Value>()));

/// Bit position of `used` in the header's `aux` word.
const USED_SHIFT: u32 = 8;
/// Bit position of `limit` in the header's `aux` word.
const LIMIT_SHIFT: u32 = 16;
/// Bit position of the cached trailing field count plus one.
const FIELDS_SHIFT: u32 = 24;
/// Mask of one count.
const COUNT_MASK: u32 = 0xFF;

/// `InstanceLayout::dict_field` sentinel when a class keeps a retired instance's
/// materialised `__dict__` in inline slot 0 (`limit == 0`, `used == 0`) instead of
/// allocating a trailing field.
///
/// `InstanceLayout::fields` still counts the logical dict slot so layout-difference checks
/// (`member_fields`, `__basicsize__`) stay exact, while [`trailing_fields`] reports 0
/// physical trailing fields.
pub const INLINE_DICT_FIELD: u16 = InstanceLayout::NO_FIELD - 1;

/// True when `layout` keeps a retired instance's `__dict__` in inline slot 0.
#[inline(always)]
pub const fn has_inline_dict(layout: InstanceLayout) -> bool {
    layout.dict_field == INLINE_DICT_FIELD
}

/// Physical trailing `Value` fields allocated after an object's content (excludes the
/// virtual dict slot of [`INLINE_DICT_FIELD`] classes).
#[inline(always)]
pub const fn trailing_fields(layout: InstanceLayout) -> usize {
    if has_inline_dict(layout) {
        layout.fields.saturating_sub(1) as usize
    } else {
        layout.fields as usize
    }
}

// SAFETY: `#[repr(C)]` with the header first; all-zero is valid (no inline slots); `trace`
// reports every initialised inline slot (`[0, used)`; the shared trace walks the fields after
// them); `size` is the struct plus the inline slots, exactly what `new` allocates (and
// `size_of::<Self>()` for the capacity-0 objects other packages allocate).
unsafe impl HeapObject for Instance {
    const KIND: ObjKind = ObjKind::Instance;

    fn trace(&self, tracer: &mut Tracer) {
        let aux = self.header.aux();
        let used = ((aux >> USED_SHIFT) & COUNT_MASK) as usize;
        if used != 0 {
            // SAFETY: slots `[0, used)` follow the struct and are initialised.
            tracer.values(unsafe { slice::from_raw_parts(self.values(), used) });
        } else if (aux & COUNT_MASK) != 0 && ((aux >> LIMIT_SHIFT) & COUNT_MASK) == 0 {
            // SAFETY: the live object's type pointer refers to a live `Type`.
            let ty = unsafe { &*self.header.ty().cast::<Type>() };
            if has_inline_dict(ty.layout()) {
                // SAFETY: a retired inline-dict instance holds its `__dict__` (or `UNBOUND`)
                // in inline slot 0.
                tracer.value(unsafe { self.values().read() });
            }
        }
    }

    fn trace_cached_fields(&self, tracer: &mut Tracer) -> bool {
        let aux = self.header.aux();
        let cached = (aux >> FIELDS_SHIFT) as usize;
        if cached == 0 {
            return false;
        }
        let values = self.values();
        let used = ((aux >> USED_SHIFT) & COUNT_MASK) as usize;
        if cached == 1 {
            if used != 0 {
                // SAFETY: slots `[0, used)` follow the struct and are initialised.
                tracer.values(unsafe { slice::from_raw_parts(values, used) });
            } else if (aux & COUNT_MASK) != 0 && ((aux >> LIMIT_SHIFT) & COUNT_MASK) == 0 {
                // SAFETY: `cached == 1` (`trailing_fields == 0`) with `capacity != 0` and
                // `limit == 0` is a retired inline-dict instance whose dict lives in slot 0.
                tracer.value(unsafe { values.read() });
            }
            return true;
        }
        let fields = cached - 1;
        let capacity = (aux & COUNT_MASK) as usize;
        if used == capacity {
            // SAFETY: all inline slots are initialized, followed immediately by the fields.
            tracer.values(unsafe { slice::from_raw_parts(values, used + fields) });
        } else {
            if used != 0 {
                // SAFETY: slots `[0, used)` are initialized.
                tracer.values(unsafe { slice::from_raw_parts(values, used) });
            }
            // SAFETY: trailing fields follow the inline slots and are initialized.
            tracer.values(unsafe { slice::from_raw_parts(values.add(capacity), fields) });
        }
        true
    }

    fn size(&self) -> usize {
        size_of::<Self>() + self.capacity() * size_of::<Value>()
    }
}

impl Instance {
    /// The first inline value slot.
    #[inline(always)]
    const fn values(&self) -> *mut Value {
        ptr::from_ref(self)
            .cast_mut()
            .cast::<u8>()
            .wrapping_add(size_of::<Self>())
            .cast()
    }

    /// The first trailing field (§4.4): after the struct and its inline slots.
    #[inline(always)]
    pub(crate) const fn fields_ptr(&self) -> *mut Value {
        let content = size_of::<Self>() + self.capacity() * size_of::<Value>();
        ptr::from_ref(self)
            .cast_mut()
            .cast::<u8>()
            .wrapping_add(fields_offset(content))
            .cast()
    }

    /// One more than the highest inline index that may hold a value (0 when the instance has
    /// no inline values or its dict is materialised).
    #[inline(always)]
    pub const fn used(&self) -> usize {
        ((self.header.aux() >> USED_SHIFT) & COUNT_MASK) as usize
    }

    /// Inline slots allocated after the header.
    #[inline(always)]
    const fn capacity(&self) -> usize {
        (self.header.aux() & COUNT_MASK) as usize
    }

    /// Inline slots attributes may use (0 when the instance has none or its dict is
    /// materialised).
    #[inline(always)]
    pub const fn limit(&self) -> usize {
        ((self.header.aux() >> LIMIT_SHIFT) & COUNT_MASK) as usize
    }

    /// Inline slot `index` (`< used()`), `UNBOUND` when unset.
    #[inline(always)]
    pub(crate) const fn slot(&self, index: usize) -> Value {
        debug_assert!(index < self.used(), "inline slot out of range");
        // SAFETY: every caller has checked `index < used`; slots below `used` are initialised
        // and inside the object.
        unsafe { self.values().add(index).read() }
    }

    /// The materialised `__dict__` stored in inline slot 0 of a retired inline-dict instance,
    /// or `UNBOUND` while inline storage is still active (`limit != 0`).
    #[inline(always)]
    pub(crate) const fn inline_dict(&self) -> Value {
        if self.limit() != 0 || self.capacity() == 0 {
            return Value::UNBOUND;
        }
        // SAFETY: `capacity >= 1` and `limit == 0` means the inline-dict instance was retired
        // with slot 0 initialised to a `Dict` or `UNBOUND`.
        unsafe { self.values().read() }
    }
}

impl Gc<Instance> {
    /// Publishes a newly allocated object's capacity and trailing field count.
    #[inline(always)]
    fn init_counts(self, capacity: u32, fields: u16) {
        let aux = aux_word(capacity, 0, u32::from(fields));
        // SAFETY: the new object and its trailing fields are initialized above the inline
        // storage; publishing `used == 0` does not expose any uninitialized slots.
        unsafe { (*self.header_ptr().as_ptr()).set_aux(aux) };
    }

    /// Writes the inline-value counts into the header's `aux` word.
    #[inline(always)]
    fn set_counts(self, capacity: usize, used: usize, limit: usize) {
        debug_assert!(capacity <= COUNT_MASK as usize && used <= capacity && limit <= capacity);
        let fields = self.header().aux() & (COUNT_MASK << FIELDS_SHIFT);
        let aux = fields | capacity as u32 | (used as u32) << USED_SHIFT | (limit as u32) << LIMIT_SHIFT;
        // SAFETY: the header is live (the object is held); `aux` is a plain word no reference
        // points into while this runs (as in `Gc::set_ty`), and it holds no pointer.
        unsafe { (*self.header_ptr().as_ptr()).set_aux(aux) };
    }

    /// Stores into initialised inline slot `index` (`< used()`) behind the barrier; `UNBOUND`
    /// clears it.
    #[inline]
    pub(crate) fn set_slot(self, rt: &Rt, index: usize, value: Value) {
        rt.barrier(self);
        self.store_slot(index, value);
    }

    /// The store of [`Self::set_slot`] without the barrier.
    #[inline(always)]
    fn store_slot(self, index: usize, value: Value) {
        debug_assert!(index < self.used(), "inline slot {index} out of range");
        // SAFETY: every caller has checked `index < used`; the slot lives inside the object.
        unsafe { self.values().add(index).write(value) };
    }

    /// Stores a new attribute into slot `index` (`used() <= index < limit()`): the slots in
    /// between become `UNBOUND` and `index` becomes the highest set index.
    #[inline]
    pub(crate) fn append_slot(self, rt: &Rt, index: usize, value: Value) {
        rt.barrier(self);
        self.store_appended(index, value);
    }

    /// The stores of [`Self::append_slot`] without the barrier.
    #[inline(always)]
    fn store_appended(self, index: usize, value: Value) {
        debug_assert!(
            self.used() <= index && index < self.limit(),
            "inline append {index} out of range"
        );
        let values = self.values();
        for gap in self.used()..index {
            // Volatile stores keep this gap fill from becoming a `memset_pattern16` call,
            // which would give every inline attribute append a stack frame.
            // SAFETY: below `limit <= capacity`, inside the object; initialised here before
            // `used` publishes them.
            unsafe { values.add(gap).write_volatile(Value::UNBOUND) };
        }
        // SAFETY: as above.
        unsafe { values.add(index).write(value) };
        self.set_counts(self.capacity(), index + 1, self.limit());
    }

    /// Clears the highest set slot and lowers `used` past any unset slots below it.
    pub(crate) fn clear_last(self, rt: &Rt) {
        let last = self.used() - 1;
        self.set_slot(rt, last, Value::UNBOUND);
        let mut used = last;
        while used > 0 && self.slot(used - 1).is_unbound() {
            used -= 1;
        }
        self.set_counts(self.capacity(), used, self.limit());
    }

    /// Retires the inline slots after the dict has taken over their values, permanently.
    pub(crate) fn retire_inline(self) {
        self.set_counts(self.capacity(), 0, 0);
    }

    /// Retires inline storage (if not already retired) and stores `value` (`Dict` or
    /// `UNBOUND`) in inline slot 0 behind the write barrier.
    #[inline]
    pub(crate) fn set_inline_dict(self, rt: &Rt, value: Value) {
        debug_assert!(
            self.capacity() >= 1,
            "inline dict requires at least one inline slot"
        );
        if value.is_heap() {
            rt.barrier(self);
        }
        // SAFETY: `capacity >= 1`, so slot 0 lies inside the object; writing before
        // `retire_inline` guarantees the collector never observes uninitialised slot 0.
        unsafe { self.values().write(value) };
        if self.limit() != 0 || self.used() != 0 {
            self.retire_inline();
        }
    }
}

/// The instance behind `obj` when its attributes are still inline values.
#[inline(always)]
pub(crate) fn inline_instance(obj: Value) -> Option<Gc<Instance>> {
    Gc::<Instance>::downcast(obj).filter(|instance| instance.limit() != 0)
}

/// Inline attribute value `index` of `obj` (objects-api §15.3): `None` when `obj` has no
/// inline values, `index` is past the set ones, or the slot is unset. Safe on any value.
#[inline(always)]
pub fn inline_value(obj: Value, index: u32) -> Option<Value> {
    let instance = Gc::<Instance>::downcast(obj)?;
    if index as usize >= instance.used() {
        return None;
    }
    let value = instance.slot(index as usize);
    (!value.is_unbound()).then_some(value)
}

/// Stores inline attribute value `index` of `obj` (objects-api §15.3).
///
/// Stores inline attribute value `index` of `obj` (objects-api §15.3): overwrites a set slot,
/// or appends when `index` is past every set slot and within the instance's inline slots;
/// `false` (nothing stored) otherwise, so the caller takes the generic path.
///
/// Safe on any value; the caller's type-version guard makes `index` the name's shared-key index.
#[inline(always)]
pub fn set_inline_value(rt: &Rt, obj: Value, index: u32, value: Value) -> bool {
    let Some(instance) = Gc::<Instance>::downcast(obj) else {
        return false;
    };
    let index = index as usize;
    if index < instance.used() {
        if instance.slot(index).is_unbound() {
            cold_path();
            return false;
        }
        instance.set_slot(rt, index, value);
        return true;
    }
    if index < instance.limit() {
        instance.append_slot(rt, index, value);
        return true;
    }
    false
}

/// The instance behind `obj`, without checking its family.
///
/// # Safety
/// `obj` is a heap value whose type has the `Instance` storage family.
#[inline(always)]
const unsafe fn instance_unchecked(obj: Value) -> Gc<Instance> {
    // SAFETY: the caller guarantees a heap value (non-null address) of the `Instance` family.
    unsafe { Gc::from_header(NonNull::new_unchecked(obj.as_ptr::<GcHeader>())) }
}

/// [`inline_value`] for a receiver whose family is already known.
///
/// # Safety
/// `obj` is a heap value whose type is an `Instance`-family type: a passed type-version guard
/// recorded for an inline-values plan proves it.
#[inline(always)]
pub unsafe fn inline_value_unchecked(obj: Value, index: u32) -> Option<Value> {
    // SAFETY: forwarded caller contract.
    let instance = unsafe { instance_unchecked(obj) };
    if index as usize >= instance.used() {
        cold_path();
        return None;
    }
    // SAFETY: `index < used`: an initialised slot inside the object.
    let value = unsafe { instance.values().add(index as usize).read() };
    (!value.is_unbound()).then_some(value)
}

/// [`set_inline_value`] for a receiver whose family is already known.
///
/// # Safety
/// As for [`inline_value_unchecked`].
#[inline(always)]
pub unsafe fn set_inline_value_unchecked(rt: &Rt, obj: Value, index: u32, value: Value) -> bool {
    // SAFETY: forwarded caller contract.
    let instance = unsafe { instance_unchecked(obj) };
    let index = index as usize;
    if index < instance.used() {
        if instance.slot(index).is_unbound() {
            cold_path();
            return false;
        }
        instance.set_slot(rt, index, value);
        return true;
    }
    if index < instance.limit() {
        instance.append_slot(rt, index, value);
        return true;
    }
    false
}

/// [`set_inline_value_unchecked`] without the write barrier, for interpreter fast paths that
/// have just tested that the barrier would do nothing.
///
/// # Safety
/// As for [`set_inline_value_unchecked`], and `gc::Heap::needs_barrier` returned false for
/// `obj`'s header with no allocation, collection or safepoint since (gc.md (b), "Barrier
/// tests in fast handlers").
#[inline(always)]
pub unsafe fn set_inline_value_unwatched(obj: Value, index: u32, value: Value) -> bool {
    // SAFETY: forwarded caller contract.
    let instance = unsafe { instance_unchecked(obj) };
    let index = index as usize;
    if index < instance.used() {
        if instance.slot(index).is_unbound() {
            cold_path();
            return false;
        }
        instance.store_slot(index, value);
        return true;
    }
    if index < instance.limit() {
        instance.store_appended(index, value);
        return true;
    }
    false
}

/// Trailing field `field` of an `Instance`-family receiver of a field plan; `UNBOUND` when
/// unset.
///
/// # Safety
/// `obj` is a heap value whose type is an `Instance`-family type with more than `field`
/// fields: a passed type-version guard recorded for a field plan of such a type proves it.
#[inline(always)]
pub unsafe fn field_unchecked(obj: Value, field: u32) -> Value {
    // SAFETY: forwarded caller contract: `field` is in range of the instance's fields.
    unsafe {
        instance_unchecked(obj)
            .fields_ptr()
            .add(field as usize)
            .read()
    }
}

/// Stores trailing field `field` of an `Instance`-family receiver of a field plan, behind
/// the barrier.
///
/// # Safety
/// As for [`field_unchecked`].
#[inline(always)]
pub unsafe fn set_field_unchecked(rt: &Rt, obj: Value, field: u32, value: Value) {
    // SAFETY: forwarded caller contract.
    let instance = unsafe { instance_unchecked(obj) };
    rt.barrier(instance);
    // SAFETY: in range of the instance's fields (caller contract); the barrier ran (G3).
    unsafe { instance.fields_ptr().add(field as usize).write(value) };
}

/// Stores an immediate in a trailing field without a barrier.
///
/// # Safety
/// As for [`field_unchecked`], and `value` must not be a heap value.
#[inline(always)]
pub unsafe fn set_immediate_field_unchecked(obj: Value, field: u32, value: Value) {
    debug_assert!(!value.is_heap());
    // SAFETY: caller contract proves the slot exists and cannot acquire a heap edge.
    unsafe {
        instance_unchecked(obj)
            .fields_ptr()
            .add(field as usize)
            .write(value);
    }
}

/// Stores an immediate in a trailing field of an `Instance`, without a write barrier:
/// no heap edge can be created.
///
/// Returns false without writing for a heap value, another
/// storage family, or an out-of-bounds field.
#[inline(always)]
pub fn set_immediate_field(obj: Value, field: u32, value: Value) -> bool {
    if value.is_heap() {
        return false;
    }
    let Some(slot) = Gc::<Instance>::downcast(obj).and_then(|inst| instance_field(inst, field))
    else {
        return false;
    };
    // SAFETY: `instance_field` checked the index and the immediate needs no barrier.
    unsafe { slot.write(value) };
    true
}

/// The address of trailing field `field` of an `Instance` (found from the instance header, no
/// size call); `None` when out of range.
#[inline(always)]
fn instance_field(instance: Gc<Instance>, field: u32) -> Option<*mut Value> {
    if field >= trailing_fields(instance.ty().layout()) as u32 {
        cold_path();
        return None;
    }
    // SAFETY: the instance has `trailing_fields` fields after its inline slots.
    Some(unsafe { instance.fields_ptr().add(field as usize) })
}

/// The trailing fields of `obj` read off its header alone: an `Instance` whose `aux` word
/// caches their count (every instance this module allocates), so neither the family's size
/// entry nor the type's layout is consulted. `None` for any other value. A native type
/// validates its receiver once with this and then reads and writes its state through the
/// returned view.
#[inline(always)]
pub fn cached_fields(obj: Value) -> Option<Fields> {
    let instance = Gc::<Instance>::downcast(obj)?;
    let cached = (instance.header().aux() >> FIELDS_SHIFT) as usize;
    if cached == 0 {
        cold_path();
        return None;
    }
    // SAFETY: `fields_ptr` is inside the live instance (never null), and a nonzero cached
    // count is one more than the trailing fields it was allocated with.
    Some(unsafe {
        Fields::from_parts(instance.header_ptr(), NonNull::new_unchecked(instance.fields_ptr()), cached - 1)
    })
}

/// Trailing field `field` of `obj` (§4.4); `UNBOUND` when unset or absent. Safe on any value.
#[inline(always)]
pub fn field(rt: &Rt, obj: Value, field: u32) -> Value {
    if let Some(instance) = Gc::<Instance>::downcast(obj) {
        if field == u32::from(INLINE_DICT_FIELD) && has_inline_dict(instance.ty().layout()) {
            return instance.inline_dict();
        }
        // SAFETY: a field of the live instance.
        return instance_field(instance, field)
            .map_or(Value::UNBOUND, |slot| unsafe { slot.read() });
    }
    // A native receiver's `__dict__` (a JS method load's shadow check) without the family
    // dispatch.
    if let Some(native) = Gc::<crate::native::Native>::downcast(obj) {
        return crate::native::field(native, field as usize);
    }
    match rt.fields(obj) {
        Some(fields) if (field as usize) < fields.len() => fields.get(field as usize),
        _ => {
            cold_path();
            Value::UNBOUND
        }
    }
}

/// Where the trailing fields of a builtin-family object (the storage of a `dict`, `int`,
/// `str`, `bytes`, `list`, `tuple`, `set`, exception, native … subclass instance) begin, in the form
/// compiled code evaluates on the object itself: field 0 lies
/// `round_up(base + (count << shift), 8) + extra` bytes from the header, where `count` is the
/// immutable length word its family sizes it by (0 without one), while the pinned word
/// holds. The object's type (which compiled code guards) fixes its family and field count;
/// the formula equals `fields_offset` of the family's content size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FieldsAt {
    /// A word that selects the size formula, guarded by compiled code; `None` when the
    /// family has one formula.
    pub pin: Option<FieldsPin>,
    /// The length word the content size scales with; `None` for a fixed size.
    pub count: Option<FieldsCount>,
    /// Bytes before rounding, with `count` 0.
    pub base: usize,
    /// `count << shift` bytes are added to `base` before rounding.
    pub shift: u32,
    /// Bytes added after rounding up to a word.
    pub extra: usize,
}

/// The word at byte `offset` of an object (a `u64` when `wide`, else a `u32`), masked by
/// `mask`, equals `value`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FieldsPin {
    /// Byte offset from the header.
    pub offset: usize,
    /// Whether the word is a `u64` rather than a `u32`.
    pub wide: bool,
    /// Bits of the word that select the formula.
    pub mask: u64,
    /// Their observed value.
    pub value: u64,
}

impl FieldsPin {
    /// The `mask` bits of the `u32` word at `offset` equal `value`.
    #[must_use]
    pub const fn word(offset: usize, mask: u32, value: u32) -> Self {
        Self { offset, wide: false, mask: mask as u64, value: value as u64 }
    }
}

/// An immutable length word of an object: a `u32` (`wide == false`) or a `usize`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FieldsCount {
    /// Byte offset from the header.
    pub offset: usize,
    /// Whether the word is a `usize` rather than a `u32`.
    pub wide: bool,
}

impl FieldsAt {
    /// A fixed content size of `size` bytes.
    #[must_use]
    pub const fn fixed(size: usize) -> Self {
        Self { pin: None, count: None, base: size, shift: 0, extra: 0 }
    }

    /// The byte offset of field 0 when the length word reads `count`.
    #[must_use]
    pub const fn offset(self, count: usize) -> usize {
        (self.base + (count << self.shift)).next_multiple_of(8) + self.extra
    }
}

/// The [`FieldsAt`] formula of the object behind `obj`, valid for every object of its type
/// that satisfies the returned pin; `None` for an immediate, an `Instance` (whose fields
/// follow its inline capacity, see [`field`]) and families without trailing-field support
/// in compiled code.
#[must_use]
pub fn fields_at(obj: Value) -> Option<FieldsAt> {
    let object = crate::object_of(obj)?;
    // SAFETY: a heap value points at a live object.
    let header = unsafe { object.as_ref() };
    // `aux` selects a dict's ordinary or compact (inline values) layout and an int's inline,
    // wide or digit-count representation: pin the observed one.
    let pinned = |size| FieldsAt {
        pin: Some(FieldsPin::word(GcHeader::AUX_OFFSET, u32::MAX, header.aux())),
        ..FieldsAt::fixed(size)
    };
    match header.kind() {
        ObjKind::Dict => Some(pinned(Gc::<crate::dict::Dict>::downcast(obj)?.size())),
        ObjKind::BigInt => Some(pinned(Gc::<int::BigInt>::downcast(obj)?.size())),
        ObjKind::Str => Some(Gc::<crate::string::Str>::downcast(obj)?.fields_at()),
        // The static operations table fixes the payload's size (zero before publication).
        ObjKind::Native => {
            let native = Gc::<crate::native::Native>::downcast(obj)?;
            Some(FieldsAt {
                pin: Some(FieldsPin {
                    offset: crate::native::Native::OPERATIONS_OFFSET,
                    wide: true,
                    mask: u64::MAX,
                    value: native.operations_address() as u64,
                }),
                ..FieldsAt::fixed(native.size())
            })
        }
        kind => KNOWN_FIELDS.iter().find(|&&(known, _)| known == kind).map(|&(_, at)| at),
    }
}

/// The [`fields_at`] formulas machine code compiled without an observed receiver (the
/// baseline tier) tries in order, by the object's family and then its pin: every family
/// `fields_at` handles but natives (whose pin is their operations table), in its common
/// representations (an ordinary dict, an inline int, a str with inline units of each width).
/// Any other representation takes the caller's slow path.
pub const KNOWN_FIELDS: &[(ObjKind, FieldsAt)] = {
    const fn count(offset: usize, wide: bool, base: usize, shift: u32) -> FieldsAt {
        FieldsAt { pin: None, count: Some(FieldsCount { offset, wide }), base, shift, extra: 0 }
    }
    const fn plain(size: usize) -> FieldsAt {
        FieldsAt { pin: Some(FieldsPin::word(GcHeader::AUX_OFFSET, u32::MAX, 0)), ..FieldsAt::fixed(size) }
    }
    use crate::string::Str;
    &[
        (ObjKind::Dict, plain(crate::dict::Dict::ORDINARY_SIZE)),
        (ObjKind::BigInt, plain(int::INLINE_SIZE)),
        (ObjKind::List, count(crate::list::List::INLINE_OFFSET, false, size_of::<crate::list::List>(), 3)),
        (ObjKind::Tuple, count(crate::tuple::Tuple::LEN_OFFSET, true, size_of::<crate::tuple::Tuple>(), 3)),
        (ObjKind::Bytes, count(crate::bytes::Bytes::LEN_OFFSET, true, size_of::<crate::bytes::Bytes>() + 1, 0)),
        (ObjKind::Exception, count(GcHeader::AUX_OFFSET, false, size_of::<crate::exceptions::Exception>(), 3)),
        (ObjKind::Str, Str::inline_fields_at(1)),
        (ObjKind::Str, Str::inline_fields_at(0)),
        (ObjKind::Str, Str::inline_fields_at(2)),
        (ObjKind::Str, Str::inline_fields_at(4)),
        (ObjKind::Set, FieldsAt::fixed(size_of::<crate::set::Set>())),
        (ObjKind::FrozenSet, FieldsAt::fixed(size_of::<crate::set::FrozenSet>())),
        (ObjKind::ByteArray, FieldsAt::fixed(size_of::<crate::bytes::ByteArray>())),
        (ObjKind::FrozenDict, FieldsAt::fixed(size_of::<crate::dict::FrozenDict>())),
    ]
};

/// Trailing field `field` of a builtin-family object located by [`fields_at`], without the
/// runtime's family dispatch; `None` for other receivers or a field its type lacks.
#[must_use]
pub fn family_field(obj: Value, field: u32) -> Option<Value> {
    let at = fields_at(obj)?;
    let object = crate::object_of(obj)?;
    if field as usize >= trailing_fields(crate::layout::header_type(object).layout()) {
        return None;
    }
    let base = object.as_ptr().cast::<u8>();
    let count = at.count.map_or(0, |count| {
        // SAFETY: the length word of the live object, inside its content.
        unsafe {
            if count.wide {
                base.add(count.offset).cast::<usize>().read()
            } else {
                base.add(count.offset).cast::<u32>().read() as usize
            }
        }
    });
    // SAFETY: the formula locates the object's trailing fields, which hold `field`.
    Some(unsafe { base.add(at.offset(count) + field as usize * 8).cast::<Value>().read() })
}

/// Stores into trailing field `field` of `obj` behind the barrier; nothing when absent.
#[inline(always)]
pub fn set_field(rt: &Rt, obj: Value, field: u32, value: Value) {
    if let Some(instance) = Gc::<Instance>::downcast(obj) {
        if field == u32::from(INLINE_DICT_FIELD) && has_inline_dict(instance.ty().layout()) {
            instance.set_inline_dict(rt, value);
            return;
        }
        if let Some(slot) = instance_field(instance, field) {
            rt.barrier(instance);
            // SAFETY: a field of the live instance; the barrier ran (G3).
            unsafe { slot.write(value) };
        }
        return;
    }
    if let Some(fields) = rt.fields(obj)
        && (field as usize) < fields.len()
    {
        fields.set(rt, field as usize, value);
    }
}

/// The layout of an `Instance`-family type with `fields` fields and no `__dict__`.
pub const fn layout(fields: u16) -> InstanceLayout {
    InstanceLayout {
        fields,
        basic_size: size_of::<Instance>() as u32,
        ..InstanceLayout::family(ObjKind::Instance)
    }
}

/// Registers the family and sets the layouts and namespaces of `object`'s storage and of
/// `NoneType`, `NotImplementedType`, `ellipsis` (§5.3) and `UndefinedType`.
pub fn init(rt: &mut Rt) -> PyResult<()> {
    rt.register_kind::<Instance>();
    for builtin in [
        BuiltinType::Object,
        BuiltinType::NoneType,
        BuiltinType::NotImplementedType,
        BuiltinType::Ellipsis,
        BuiltinType::UndefinedType,
    ] {
        rt.set_builtin_layout(builtin, layout(0));
    }
    rt.set_builtin_methods(BuiltinType::NoneType, NONE_METHODS);
    rt.set_builtin_methods(BuiltinType::NotImplementedType, NOT_IMPLEMENTED_METHODS);
    rt.set_builtin_methods(BuiltinType::Ellipsis, ELLIPSIS_METHODS);
    rt.set_builtin_methods(BuiltinType::UndefinedType, UNDEFINED_METHODS);
    Ok(())
}

/// Gets the state saved for an object.
///
/// The state `pickle` and `copy` save for `object` (CPython's `_PyObject_GetState`):
/// `object.__getstate__()`, honouring an overriding `__getstate__`; the default gives
/// `None` without state, the instance dict, or `(dict or None, slots)` for `__slots__`
/// members. May run Python code (`__getstate__`, `copyreg._slotnames`).
pub fn getstate(rt: &mut Rt, object: Value) -> PyResult<Value> {
    typeops::object_getstate(rt, object, false)
}

/// The inline attribute capacity of `ty`'s instances (§15.1).
///
/// A class's first allocation (or the first trace that allocates one) decides it from the
/// class as decorated by then; it stays fixed from then on. Runs no Python code.
#[inline(always)]
pub fn capacity(rt: &Rt, ty: Gc<Type>) -> u16 {
    ty.inline_capacity()
        .unwrap_or_else(|| typeops::decide_inline_capacity(rt, ty))
}

/// A new instance of `ty` (an `Instance`-family type), every field `UNBOUND`, with the
/// type's inline attribute [`capacity`] (§15.1). Runs no Python code.
#[inline]
pub fn new(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Value> {
    let capacity = usize::from(capacity(rt, ty));
    let size = size_of::<Instance>() + capacity * size_of::<Value>();
    // SAFETY: the family's content is the header (written by the allocator, with `aux = 0`)
    // and the inline slots, which are read and traced only below `used`, 0 until an append;
    // the counts are written below before anything can allocate; until then only this local
    // refers to the object.
    let instance = unsafe { rt.alloc_uninit::<Instance>(ty, size)? };
    instance.init_counts(capacity as u32, trailing_fields(ty.layout()) as u16);
    Ok(instance.value(rt))
}

/// [`new`] for a native type whose own instances have exactly `N` trailing fields, no inline
/// attribute slots and no `__del__` (the native type itself, such as a JS `Promise`): the
/// allocation's size class and the `UNBOUND` field stores are constants. Any other type (a
/// subclass with more fields, inline attributes or a finalizer) goes through [`new`]. Runs no
/// Python code.
#[inline]
pub fn new_fixed<const N: usize>(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Value> {
    if trailing_fields(ty.layout()) != N
        || ty.has_flags(TypeFlags::HAS_FINALIZER)
        || ty.inline_capacity() != Some(0)
    {
        return new_outlined(rt, ty);
    }
    // SAFETY: as in `new`, with no inline slots; `ty` has `N` trailing fields and no
    // finalizer, as `alloc_uninit_fields` requires.
    let instance = unsafe { rt.alloc_uninit_fields::<Instance, N>(ty, size_of::<Instance>())? };
    instance.init_counts(0, N as u16);
    Ok(instance.value(rt))
}

/// [`new`] as a call, for the callers whose common case allocates otherwise.
#[cold]
#[inline(never)]
fn new_outlined(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Value> {
    new(rt, ty)
}

/// [`new`] with its first trailing fields set to `fields` (a native type's own state, such as
/// a `datetime`'s), the others `UNBOUND`. For a type with exactly `N` trailing fields and no
/// `__del__` (the native type itself) the allocation's size class and the field stores are
/// constants; any other type (a subclass with more fields) goes through [`new`]. Runs no
/// Python code.
///
/// # Panics
/// When `ty` has fewer than `N` trailing fields.
#[inline]
pub fn new_with_fields<const N: usize>(rt: &mut Rt, ty: Gc<Type>, fields: [Value; N]) -> PyResult<Value> {
    let instance = if trailing_fields(ty.layout()) == N && !ty.has_flags(TypeFlags::HAS_FINALIZER) {
        let capacity = usize::from(capacity(rt, ty));
        let size = size_of::<Instance>() + capacity * size_of::<Value>();
        // SAFETY: as in `new`; `ty` has `N` trailing fields and no finalizer, as
        // `alloc_uninit_fields` requires.
        let instance = unsafe { rt.alloc_uninit_fields::<Instance, N>(ty, size)? };
        instance.init_counts(capacity as u32, N as u16);
        instance
    } else {
        Gc::<Instance>::downcast(new(rt, ty)?).expect("`new` makes an instance")
    };
    let slots = instance.fields();
    for (index, value) in fields.into_iter().enumerate() {
        slots.set(rt, index, value);
    }
    Ok(instance.value(rt))
}

/// [`new`] without registering the instance for finalization when `ty` has `__del__`: for a
/// native type whose own `__del__` the caller knows has nothing to do for this instance
/// ([`Rt::alloc_uninit_unfinalized`]).
#[inline]
pub fn new_unfinalized(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Value> {
    let capacity = usize::from(capacity(rt, ty));
    let size = size_of::<Instance>() + capacity * size_of::<Value>();
    // SAFETY: as in `new`.
    let instance = unsafe { rt.alloc_uninit_unfinalized::<Instance>(ty, size)? };
    instance.init_counts(capacity as u32, trailing_fields(ty.layout()) as u16);
    Ok(instance.value(rt))
}

/// [`new`] from the heap's already charged grant, which never collects, raises or runs code.
///
/// `None` (nothing allocated) when `ty` is not a plain `Instance`-family class (trailing
/// fields, `__del__`, abstract, capacity not yet decided) or the grant is empty. The
/// interpreter's fast `new C(...)` (`vm::ops::calls`) allocates its receiver here, where no
/// collection may run.
#[inline]
pub fn try_new_granted(rt: &mut Rt, ty: Gc<Type>) -> Option<Value> {
    if ty.layout().kind != Some(ObjKind::Instance)
        || trailing_fields(ty.layout()) != 0
        || ty.has_flags(TypeFlags::HAS_FINALIZER)
        || ty.has_flags(TypeFlags::ABSTRACT)
    {
        return None;
    }
    let capacity = usize::from(ty.inline_capacity()?);
    let size = size_of::<Instance>() + capacity * size_of::<Value>();
    let header = rt
        .heap_mut()
        .try_alloc_granted(ObjKind::Instance, ty.as_ptr().cast(), size)?;
    // SAFETY: a successful grant is a fresh, zeroed object of family `Instance`, type `ty` and
    // `size` bytes: the counts below make its zero inline slots unused.
    let instance = unsafe { Gc::<Instance>::from_header(header) };
    instance.init_counts(capacity as u32, 0);
    Some(instance.value(rt))
}

/// Where [`new`] puts things in an instance of `ty`: what compiled code that inlines the
/// allocation must write (docs/contracts/gc.md "Inline allocation in compiled code").
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FreshLayout {
    /// Allocation size in bytes, header included.
    pub size: usize,
    /// The inline slots' capacity (slots start right after the header).
    pub capacity: usize,
    /// Byte offset of the first trailing field, each set to `UNBOUND`.
    pub fields_offset: usize,
    /// The number of trailing fields.
    pub fields: usize,
}

impl FreshLayout {
    /// The header `aux` word of the instance after its first `bound` inline slots were
    /// appended.
    pub const fn aux(&self, bound: u32) -> u32 {
        aux_word(self.capacity as u32, bound, self.fields as u32)
    }
}

/// The layout of a [`new`] instance of `ty`, an `Instance`-family type; `None` while no
/// allocation has decided the type's [`capacity`].
pub fn fresh_layout(ty: Gc<Type>) -> Option<FreshLayout> {
    let capacity = usize::from(ty.inline_capacity()?);
    let content = size_of::<Instance>() + capacity * size_of::<Value>();
    let fields = trailing_fields(ty.layout());
    let offset = fields_offset(content);
    Some(FreshLayout {
        size: offset + fields * size_of::<Value>(),
        capacity,
        fields_offset: offset,
        fields,
    })
}

/// Replaces the initialized slot count in an instance's `aux` word.
pub const fn aux_with_used(aux: u32, used: u32) -> u32 {
    debug_assert!(used <= (aux & COUNT_MASK));
    (aux & !(COUNT_MASK << USED_SHIFT)) | (used << USED_SHIFT)
}

/// The `aux` word of a fresh instance with `capacity` slots, `bound` initialized, and
/// `fields` trailing values.
pub const fn aux_word(capacity: u32, bound: u32, fields: u32) -> u32 {
    debug_assert!(bound <= capacity && capacity <= COUNT_MASK);
    let cached = if fields < COUNT_MASK { fields + 1 } else { 0 };
    cached << FIELDS_SHIFT | capacity | bound << USED_SHIFT | capacity << LIMIT_SHIFT
}

/// The namespace of `NoneType`.
static NONE_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(none_new))
        .with_doc("Create and return a new object.  See help(type) for accurate signature."),
    MethodDef::method("__repr__", NativeFn::NoArgs(none_repr)).with_doc("Return repr(self)."),
    MethodDef::method("__bool__", NativeFn::NoArgs(none_bool)).with_doc("True if self else False"),
    MethodDef::method("__hash__", NativeFn::NoArgs(none_hash)).with_doc("Return hash(self)."),
    MethodDef::method("__eq__", NativeFn::OneArg(none_eq)).with_doc("Return self==value."),
    MethodDef::method("__ne__", NativeFn::OneArg(none_ne)).with_doc("Return self!=value."),
    MethodDef::method("__lt__", NativeFn::OneArg(unordered)).with_doc("Return self<value."),
    MethodDef::method("__le__", NativeFn::OneArg(unordered)).with_doc("Return self<=value."),
    MethodDef::method("__gt__", NativeFn::OneArg(unordered)).with_doc("Return self>value."),
    MethodDef::method("__ge__", NativeFn::OneArg(unordered)).with_doc("Return self>=value."),
];

/// The namespace of `NotImplementedType`.
static NOT_IMPLEMENTED_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(not_implemented_new))
        .with_doc("Create and return a new object.  See help(type) for accurate signature."),
    MethodDef::method("__repr__", NativeFn::NoArgs(not_implemented_repr))
        .with_doc("Return repr(self)."),
    MethodDef::method("__bool__", NativeFn::NoArgs(not_implemented_bool))
        .with_doc("True if self else False"),
    MethodDef::method("__reduce__", NativeFn::NoArgs(not_implemented_repr))
        .with_doc("Helper for pickle."),
];

/// The namespace of `ellipsis`.
static ELLIPSIS_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(ellipsis_new))
        .with_doc("Create and return a new object.  See help(type) for accurate signature."),
    MethodDef::method("__repr__", NativeFn::NoArgs(ellipsis_repr)).with_doc("Return repr(self)."),
    MethodDef::method("__reduce__", NativeFn::NoArgs(ellipsis_repr)).with_doc("Helper for pickle."),
];

/// `hash(undefined)`: a constant (ASCII `UNDE`), shared by `UndefinedType.__hash__` and the
/// `crate::hashing::hash` fast path.
pub const UNDEFINED_HASH: i64 = 0x554E_4445;

/// The namespace of `UndefinedType`, the type of `JavaScript`'s `undefined`.
static UNDEFINED_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(undefined_new))
        .with_doc("Create and return a new object.  See help(type) for accurate signature."),
    MethodDef::method("__repr__", NativeFn::NoArgs(undefined_repr)).with_doc("Return repr(self)."),
    MethodDef::method("__str__", NativeFn::NoArgs(undefined_repr)).with_doc("Return str(self)."),
    MethodDef::method("__bool__", NativeFn::NoArgs(undefined_bool))
        .with_doc("True if self else False"),
    MethodDef::method("__hash__", NativeFn::NoArgs(undefined_hash)).with_doc("Return hash(self)."),
    MethodDef::method("__eq__", NativeFn::OneArg(undefined_eq)).with_doc("Return self==value."),
    MethodDef::method("__ne__", NativeFn::OneArg(undefined_ne)).with_doc("Return self!=value."),
    MethodDef::method("__lt__", NativeFn::OneArg(unordered)).with_doc("Return self<value."),
    MethodDef::method("__le__", NativeFn::OneArg(unordered)).with_doc("Return self<=value."),
    MethodDef::method("__gt__", NativeFn::OneArg(unordered)).with_doc("Return self>value."),
    MethodDef::method("__ge__", NativeFn::OneArg(unordered)).with_doc("Return self>=value."),
];

/// `TypeError: X takes no arguments` unless the call has none.
fn no_arguments(rt: &mut Rt, args: &[Value], type_name: &str) -> PyResult<()> {
    if args.is_empty() {
        return Ok(());
    }
    Err(rt.raise(
        Exc::TypeError,
        format_args!("{type_name} takes no arguments"),
    ))
}

/// `NoneType()`: the `None` singleton.
fn none_new(rt: &mut Rt, _cls: Value, args: &[Value], _kwnames: Value) -> PyResult<Value> {
    no_arguments(rt, args, "NoneType")?;
    Ok(Value::NONE)
}

/// `repr(None)`.
const fn none_repr(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(rt.name(Name::NoneText))
}

/// `bool(None)`.
const fn none_bool(_rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(Value::FALSE)
}

/// `hash(None)`: a constant since CPython 3.12.
fn none_hash(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    int::from_i64(rt, 0xFCA8_6420)
}

/// `None == other`: true only for `None`.
const fn none_eq(_rt: &mut Rt, _this: Value, other: Value) -> PyResult<Value> {
    Ok(if other.is_none() {
        Value::TRUE
    } else {
        Value::NOT_IMPLEMENTED
    })
}

/// `None != other`.
const fn none_ne(_rt: &mut Rt, _this: Value, other: Value) -> PyResult<Value> {
    Ok(if other.is_none() {
        Value::FALSE
    } else {
        Value::NOT_IMPLEMENTED
    })
}

/// Orderings of `None` and `undefined`: `NotImplemented`.
const fn unordered(_rt: &mut Rt, _this: Value, _other: Value) -> PyResult<Value> {
    Ok(Value::NOT_IMPLEMENTED)
}

/// `NotImplementedType()`: the `NotImplemented` singleton.
fn not_implemented_new(
    rt: &mut Rt,
    _cls: Value,
    args: &[Value],
    _kwnames: Value,
) -> PyResult<Value> {
    no_arguments(rt, args, "NotImplementedType")?;
    Ok(Value::NOT_IMPLEMENTED)
}

/// `repr(NotImplemented)`.
const fn not_implemented_repr(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(rt.name(Name::NotImplementedText))
}

/// `bool(NotImplemented)` is an error.
fn not_implemented_bool(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Err(rt.raise(
        Exc::TypeError,
        "NotImplemented should not be used in a boolean context",
    ))
}

/// `ellipsis()`: the `Ellipsis` singleton.
fn ellipsis_new(rt: &mut Rt, _cls: Value, args: &[Value], _kwnames: Value) -> PyResult<Value> {
    no_arguments(rt, args, "EllipsisType")?;
    Ok(Value::ELLIPSIS)
}

/// `repr(Ellipsis)`.
const fn ellipsis_repr(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(rt.name(Name::EllipsisText))
}

/// `UndefinedType()`: the `undefined` singleton.
fn undefined_new(rt: &mut Rt, _cls: Value, args: &[Value], _kwnames: Value) -> PyResult<Value> {
    no_arguments(rt, args, "UndefinedType")?;
    Ok(Value::UNDEFINED)
}

/// `repr(undefined)` and `str(undefined)`.
const fn undefined_repr(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(rt.name(Name::UndefinedText))
}

/// `bool(undefined)`.
const fn undefined_bool(_rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(Value::FALSE)
}

/// `hash(undefined)`: [`UNDEFINED_HASH`].
fn undefined_hash(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    int::from_i64(rt, UNDEFINED_HASH)
}

/// `undefined == other`: true only for `undefined`.
const fn undefined_eq(_rt: &mut Rt, _this: Value, other: Value) -> PyResult<Value> {
    Ok(if other.is_undefined() {
        Value::TRUE
    } else {
        Value::NOT_IMPLEMENTED
    })
}

/// `undefined != other`.
const fn undefined_ne(_rt: &mut Rt, _this: Value, other: Value) -> PyResult<Value> {
    Ok(if other.is_undefined() {
        Value::FALSE
    } else {
        Value::NOT_IMPLEMENTED
    })
}
