//! Storage for repeated concatenation. Each published `str` names an immutable prefix,
//! not a mutable string. Only the unused tail of the latest prefix's buffer may be
//! written. Appending to an older alias, widening, or running out of room forks a new
//! buffer. No liveness proof or special treatment of frames/trace exits is needed.

use core::{cell::Cell, ptr};

use abi::Value;

use super::{CONCAT, Str, clear_utf16_index, copy_into, fresh_value, init_fields, len, storage_size, tail_size};
use crate::{BuiltinType, Gc, PyResult, Rt};

/// A GC buffer of this header followed by `capacity` canonical units. Nothing but a
/// prefix's unused tail is writable; the buffer never moves and contains no GC edges.
#[repr(C)]
struct Backing {
    used: Cell<usize>,
    capacity: usize,
}

/// Trailing storage of a `Str` with `PREFIX_FLAG`. The first byte preserves the JIT's
/// unconditional, one-byte `StrData` load (including equality against a character).
#[repr(C)]
pub(super) struct Prefix {
    first_byte: u8,
    backing: *mut Backing,
    terminated: Cell<*mut u8>,
}

impl Prefix {
    pub(super) fn trace(&self, tracer: &mut gc::Tracer) {
        tracer.buffer(self.backing);
        tracer.buffer(self.terminated.get());
    }

    /// Out-of-line storage retained by this prefix, including its C copy if exported.
    /// As with other containers, sizes reported separately for aliases are not additive.
    pub(super) fn retained_bytes(&self, length: usize, width: usize) -> usize {
        // SAFETY: the live prefix traces its initialized backing header.
        let capacity = unsafe { (*self.backing).capacity };
        let cached = if self.terminated.get().is_null() {
            0
        } else {
            (length + 1) * width
        };
        size_of::<Backing>() + capacity * width + cached
    }

    #[inline]
    pub(super) const fn units(&self) -> *const u8 {
        // SAFETY: the live prefix traces the backing. Every backing allocation has room
        // for its aligned header followed by all initialized units of this prefix.
        unsafe { self.backing.add(1).cast() }
    }
}

impl Str {
    /// Byte offset, relative to the prefix descriptor, of its immutable backing pointer.
    pub const PREFIX_BACKING_OFFSET: usize = core::mem::offset_of!(Prefix, backing);
    /// Byte offset in that backing at which the canonical code points begin.
    pub const BACKING_UNITS_OFFSET: usize = size_of::<Backing>();

    #[inline]
    pub(super) fn prefix(&self) -> &Prefix {
        debug_assert!(!self.has_inline_units());
        // SAFETY: only `append` sets PREFIX_FLAG, on an initialized, aligned Prefix tail.
        unsafe { &*self.tail().cast::<Prefix>() }
    }
}

/// Append two Latin-1 strings on an existing, not-yet-full backing. The fresh
/// descriptor has a fixed size, independent of how much of the backing it exposes.
#[inline(always)]
pub(super) fn reuse_narrow(
    rt: &mut Rt, left: Gc<Str>, right: Gc<Str>, length: usize, ascii: bool,
) -> Option<PyResult<Value>> {
    let backing = left.prefix().backing;
    // SAFETY: the live left prefix traces a fully initialized backing.
    let header = unsafe { &*backing };
    let at = len(left);
    if header.used.get() != at || length > header.capacity {
        return None;
    }
    let ty = rt.ty(BuiltinType::Str);
    // SAFETY: the exact str has no instance fields. Initialize the fixed prefix and
    // tail without another allocation; `left` and `right` stay live across this one.
    let result = match unsafe { rt.alloc_uninit_fields::<Str, 0>(ty, size_of::<Str>() + size_of::<Prefix>()) } {
        Ok(result) => result,
        Err(error) => return Some(Err(error)),
    };
    init_fields(result, length, 1, ascii);
    result.state.set(result.state.get() | CONCAT | Str::PREFIX_FLAG);
    // SAFETY: the new object's aligned tail is exactly a Prefix. The first byte is
    // inherited unchanged; only unused bytes after `at` are initialized by the copy.
    unsafe {
        result.tail().cast_mut().cast::<Prefix>().write(Prefix {
            first_byte: left.prefix().first_byte,
            backing,
            terminated: Cell::new(ptr::null_mut()),
        });
        crate::layout::copy_bytes(right.payload(), backing.add(1).cast::<u8>().add(at), len(right));
    }
    header.used.set(length);
    rt.barrier(result);
    Some(Ok(fresh_value(result)))
}

/// Append to the tail of `left` if still available. Otherwise copy both inputs to new
/// storage with room for geometric growth. `fill` copies from live inputs, which can
/// include `left` or a shared prefix: their ranges end at or before a reused tail.
#[inline]
pub(super) fn append(
    rt: &mut Rt,
    left: Gc<Str>,
    length: usize,
    maximum: u32,
    fill: impl FnOnce(Gc<Str>, usize),
) -> PyResult<Value> {
    let width = super::width_for(maximum);
    storage_size(rt, length, width)?;
    let previous = if !left.has_inline_units() && left.width() == width {
        let backing = left.prefix().backing;
        // SAFETY: `left` traces the buffer; both fields were initialized at creation.
        let header = unsafe { &*backing };
        (header.used.get() == len(left) && length <= header.capacity).then_some(backing)
    } else {
        None
    };
    // Neither the allocation observer nor the collector calls Python. No published
    // bytes or buffer frontier change before the allocations succeed. The string comes
    // first: a fresh backing is allocated last, so no collection runs while the only
    // reference to it is a raw pointer in a native local; until then the string's prefix
    // has no backing (traced as none).
    let ty = rt.ty(BuiltinType::Str);
    let size = size_of::<Str>() + tail_size(false, length, width);
    // SAFETY: initialize both header fields and the traceable tail before allocating again.
    // The inputs remain native roots across allocation (GC rule G1).
    let result = unsafe { rt.alloc_uninit_fields::<Str, 0>(ty, size)? };
    init_fields(result, length, width, maximum < 128);
    let tail = result.tail().cast_mut().cast::<Prefix>();
    // SAFETY: aligned, freshly allocated tail, exclusively initialized before publication.
    unsafe {
        tail.write(Prefix {
            first_byte: 0,
            backing: previous.unwrap_or(ptr::null_mut()),
            terminated: Cell::new(ptr::null_mut()),
        });
    }
    result
        .state
        .set(result.state.get() | CONCAT | Str::PREFIX_FLAG);
    clear_utf16_index(result);
    let backing = if let Some(backing) = previous {
        backing
    } else {
        // `storage_size` already checked that `length` fits, including the larger
        // Str header and a terminator. Bound spare capacity without rounding overflow.
        let max_capacity = (isize::MAX as usize - size_of::<Backing>()) / width;
        let capacity = length.saturating_add(length / 2).min(max_capacity);
        let bytes = size_of::<Backing>() + capacity * width;
        let backing = rt.heap_buffer::<u8>(bytes)?.cast::<Backing>().as_ptr();
        // SAFETY: fresh 16-aligned heap buffer with room for header + payload; the string
        // (a native root across the allocation) publishes it at once, and the barrier
        // below covers a string promoted meanwhile.
        unsafe {
            backing.write(Backing {
                used: Cell::new(0),
                capacity,
            });
            (*tail).backing = backing;
        }
        backing
    };
    if previous.is_none() {
        copy_into(result, 0, left);
    }
    fill(result, len(left));
    // SAFETY: only bytes beyond any previously published prefix were written. The new
    // string is nonempty. Finish its inline byte from the actual (possibly widened) units.
    unsafe {
        (*tail).first_byte = result.payload().read();
        (*backing).used.set(length);
    }
    rt.barrier(result);
    Ok(result.value(rt))
}

/// Stable private C representation of this prefix. Never expose the neighboring tail
/// units as (or in place of) a terminator; Python may still hold either snapshot.
pub(super) fn terminated(rt: &mut Rt, text: Gc<Str>) -> PyResult<*mut u8> {
    let prefix = text.prefix();
    let cached = prefix.terminated.get();
    if !cached.is_null() {
        return Ok(cached);
    }
    let width = text.width();
    let bytes = len(text) * width;
    // The bounds for this allocation were established by `storage_size` at construction.
    let data = rt.heap_buffer::<u8>(bytes + width)?.as_ptr();
    // SAFETY: fresh aligned buffer, `bytes` initialized source bytes; one full zero unit.
    unsafe {
        ptr::copy_nonoverlapping(prefix.units(), data, bytes);
        data.add(bytes).write_bytes(0, width);
    }
    prefix.terminated.set(data);
    rt.barrier(text);
    Ok(data)
}
