//! Field-level safety contract of `#[native]` structs.

use core::cell::Cell;

use abi::Value;
use gc::Tracer;
use objects::{Gc, HeapObject};

/// A field that a `#[native]` struct can trace and destroy safely.
///
/// `Value` and `Gc<T>` are strong references. To mutate a collection of guest values,
/// store a handle to a guest collection and use its barrier-aware mutation APIs. A raw
/// `Cell<Value>` permits replacing a reference without notifying the GC:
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
