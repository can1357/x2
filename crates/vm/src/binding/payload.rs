//! Field-level safety contract of `#[native]` structs.

use core::cell::Cell;

use abi::Value;
use gc::Tracer;
use objects::{Gc, HeapObject, Rt, native};

use super::This;

/// A field that a `#[native]` struct can trace and destroy safely.
///
/// `Value` and `Gc<T>` are strong references fixed at construction. A guest value that
/// methods replace is a [`Slot`]; a growing collection is a guest collection, whose own
/// APIs run the barriers. A raw `Cell<Value>` permits replacing a reference without
/// notifying the GC:
///
/// ```compile_fail,E0277
/// #[vm::binding::native]
/// struct MissingBarrier(core::cell::Cell<vm::binding::Value>);
/// ```
///
/// The attribute forbids user destructors, even on payloads with no edges:
///
/// ```compile_fail,E0119
/// #[vm::binding::native]
/// struct WithDestructor;
/// impl Drop for WithDestructor { fn drop(&mut self) {} }
/// ```
///
/// # Safety
/// `trace_field` must report all the field's GC edges, and only live, strong edges, to the
/// supplied tracer without allocating, running guest code, or borrowing state that might
/// already be mutably borrowed. The field must own no out-of-line storage. It must not permit
/// a GC edge to be changed via a shared reference without the owner's write barrier.
/// Destruction must not allocate, run guest code, or dereference a GC object. For owned
/// buffers, weak tables, or a custom destructor, implement [`super::NativeObject`]
/// explicitly on the payload instead.
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be a field of a `#[native]` struct",
    label = "not a `PayloadField`",
    note = "`#[native]` accepts `Value`, `Gc<T>`, primitive scalars, a `Cell` of a scalar, and `Option`s and arrays of those",
    note = "a `Cell`/`RefCell` holding a GC reference needs a write barrier, and a Rust container owns storage the heap must be charged for: keep guest values in a guest collection, or implement `NativeObject` by hand"
)]
pub unsafe trait PayloadField: 'static {
    /// Report this field's outgoing edges without copying its storage.
    fn trace_field(&self, tracer: &mut Tracer);
}

// SAFETY: the value is its only possible edge; it owns no storage and cannot mutate itself.
unsafe impl PayloadField for Value {
    #[inline]
    fn trace_field(&self, tracer: &mut Tracer) {
        tracer.value(*self);
    }
}

/// A guest value that a payload's methods replace, such as a stream's `errored` value or
/// pending callback.
///
/// Storing needs the instance that holds the payload, so its write barrier runs: a method
/// gets it as its `this: This` parameter.
///
/// ```ignore
/// #[native(js)]
/// struct WriteState { callback: Slot }
///
/// #[native(js)]
/// impl WriteState {
///     fn defer(&self, this: This, rt: &mut Rt, callback: Value) {
///         self.callback.set(rt, this, callback);
///     }
/// }
/// ```
#[repr(transparent)]
pub struct Slot(Cell<Value>);

impl Slot {
    /// A slot holding `value` from construction on.
    pub const fn new(value: Value) -> Self {
        Self(Cell::new(value))
    }

    /// The current value.
    #[inline(always)]
    pub const fn get(&self) -> Value {
        self.0.get()
    }

    /// Replaces the value, running `owner`'s write barrier.
    ///
    /// # Panics
    /// If `owner` is not the instance whose payload holds this slot: the barrier would name
    /// the wrong object.
    #[inline]
    pub fn set(&self, rt: &Rt, owner: This, value: Value) {
        let field = core::ptr::from_ref(self).cast::<u8>();
        // A subclassable class's instance keeps its payload in a holder object.
        let owner = super::class::payload_holder(rt, owner.value()).unwrap_or(owner.value());
        let Some(holder) = native::holder(&owner, field, size_of::<Self>()) else {
            panic!("Slot::set: the owner does not hold this slot");
        };
        rt.barrier_object(holder);
        self.0.set(value);
    }

    /// Replaces the value with an immediate (`null`, `undefined`, a boolean, a small
    /// number), which adds no edge and so needs no barrier.
    ///
    /// # Panics
    /// If `value` is a heap object.
    #[inline(always)]
    pub fn set_immediate(&self, value: Value) {
        assert!(!value.is_heap(), "Slot::set_immediate: a heap value needs `set`");
        self.0.set(value);
    }
}

// SAFETY: the slot is one strong edge, traced at its current value; `set` runs the owner's
// barrier (checked to be the holder), and `set_immediate` stores no edge.
unsafe impl PayloadField for Slot {
    #[inline]
    fn trace_field(&self, tracer: &mut Tracer) {
        tracer.value(self.0.get());
    }
}

// SAFETY: a typed handle is one immutable strong edge with no destructor or external storage.
unsafe impl<T: HeapObject + 'static> PayloadField for Gc<T> {
    #[inline]
    fn trace_field(&self, tracer: &mut Tracer) {
        tracer.object(self.as_ptr());
    }
}

macro_rules! scalar_fields {
    ($($ty:ty),+ $(,)?) => {$(
        // SAFETY: primitive scalars have no GC edges, external storage, or destructor.
        unsafe impl PayloadField for $ty {
            #[inline]
            fn trace_field(&self, _: &mut Tracer) {}
        }

        // SAFETY: a Cell of this specific scalar still cannot contain an edge.
        unsafe impl PayloadField for Cell<$ty> {
            #[inline]
            fn trace_field(&self, _: &mut Tracer) {}
        }
    )+};
}

scalar_fields!(
    (),
    bool,
    char,
    u8,
    u16,
    u32,
    u64,
    u128,
    usize,
    i8,
    i16,
    i32,
    i64,
    i128,
    isize,
    f32,
    f64,
);

// SAFETY: Option only stores its discriminant and (when present) the inline, traced field.
unsafe impl<T: PayloadField> PayloadField for Option<T> {
    #[inline]
    fn trace_field(&self, tracer: &mut Tracer) {
        if let Some(field) = self {
            field.trace_field(tracer);
        }
    }
}

// SAFETY: the array adds no storage outside the payload; every element is visited.
unsafe impl<T: PayloadField, const N: usize> PayloadField for [T; N] {
    #[inline]
    fn trace_field(&self, tracer: &mut Tracer) {
        for field in self {
            field.trace_field(tracer);
        }
    }
}
