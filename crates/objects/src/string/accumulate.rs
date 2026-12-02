//! Out-of-line storage: repeated concatenation and shared slices.
//!
//! Each published accumulating `str` names an immutable prefix, not a mutable string.
//! Only the unused tail of the latest prefix's buffer may be written. Appending to an
//! older alias or widening forks a new buffer; so does running out of room, unless the
//! buffer is large enough for a mapping of its own, which grows in place instead (no copy,
//! no dead buffer left for a major collection). No liveness proof or special treatment of
//! frames/trace exits is needed.
//!
//! A large buffer also keeps [`FRONT_ROOM`] free units before its first string, so a short
//! string joined in front of the string at the start of the written units ([`prepend`])
//! is written there instead of copying the long one: `wrap + body + end` and `head + body`
//! reuse the buffer of an accumulated `body`, like `body += end` does.
//!
//! A large buffer can outlive its latest prefix, kept by older, shorter prefixes and by
//! slices of them. Each prefix reports only the units it can read (the latest one: the
//! whole buffer), so a major collection gives back the pages past the longest prefix still
//! alive ([`gc::Tracer::buffer_extent`]); slack beyond what a short prefix reads is never
//! pinned past a major.
//!
//! A shared slice ([`SLICE`]) names a run of another `str`'s units: of an inline string's
//! payload, or of a prefix's immutable published units. Its owner is that `str` (never
//! another slice), which the slice keeps alive; it is never appended to in place.

use core::{cell::Cell, ptr};

use abi::Value;

use super::{CONCAT, SLICE, Str, clear_utf16_index, copy_into, fresh_value, init_fields, len, storage_size, tail_size};
use crate::{BuiltinType, Gc, PyResult, Rt};

/// A GC buffer of this header followed by `capacity` canonical units, of which those in
/// `front..used` are written. Nothing but the unused units before `front` and after `used`
/// is writable; the buffer never moves and contains no GC edges.
#[repr(C)]
struct Backing {
    used: Cell<usize>,
    capacity: usize,
    front: Cell<usize>,
}

/// Free units a large append buffer (one with a mapping of its own) keeps before its
/// first string, for [`prepend`]: room for the escape sequences, headers and indentation
/// joined in front of an accumulated document, negligible beside the buffer.
const FRONT_ROOM: usize = 4096;

impl Backing {
    /// The first unit slot.
    #[inline(always)]
    const fn units(this: *mut Self) -> *mut u8 {
        // SAFETY: the units follow the header within the same buffer.
        unsafe { this.add(1).cast() }
    }

    /// The unit index, within the buffer `this`, of the first unit at `units` (of `width`
    /// bytes): where a prefix of the buffer starts.
    #[inline(always)]
    fn offset(this: *mut Self, units: *const u8, width: usize) -> usize {
        (units as usize - Self::units(this) as usize) / width
    }
}

/// Trailing storage of a `Str` with `PREFIX_FLAG`. The first byte preserves the JIT's
/// unconditional, one-byte `StrData` load (including equality against a character).
#[repr(C)]
pub(super) struct Prefix {
    first_byte: u8,
    /// The first canonical unit: inside an append buffer (just past its header, unless
    /// [`FRONT_ROOM`] or [`prepend`] moved it) or inside a shared slice's owner. Null only
    /// while `append` has no backing yet.
    units: *const u8,
    /// An accumulating prefix's [`Backing`] buffer, or a shared slice's owning `Str`.
    owner: *mut u8,
    terminated: Cell<*mut u8>,
}

impl Prefix {
    /// Reports the owner. A large append buffer (one with a mapping of its own) is reported
    /// with the bytes this string of `length` units of `width` bytes can still use: all of it
    /// for the latest string of the buffer, which may still append in place, else just its
    /// own units, so that a major collection gives back the pages past the longest string
    /// still alive once the latest one died ([`gc::Tracer::buffer_extent`]).
    pub(super) fn trace(&self, tracer: &mut gc::Tracer, slice: bool, length: usize, width: usize) {
        if slice {
            tracer.object(self.owner);
        } else if !self.owner.is_null() {
            let backing = self.owner.cast::<Backing>();
            // SAFETY: a published prefix's backing header is initialized and outlives it.
            let (used, capacity) = unsafe { ((*backing).used.get(), (*backing).capacity) };
            let whole = size_of::<Backing>() + capacity * width;
            if whole > gc::OWN_MAPPING_ABOVE {
                let end = Backing::offset(backing, self.units, width) + length;
                let reads = if end == used { whole } else { size_of::<Backing>() + end * width };
                tracer.buffer_extent(self.owner, reads);
            } else {
                tracer.buffer(self.owner);
            }
        }
        tracer.buffer(self.terminated.get());
    }

    /// Out-of-line storage retained by this prefix, including its C copy if exported.
    /// As with other containers, sizes reported separately for aliases are not additive:
    /// a shared slice reports the units it shares (with a terminator, as an inline copy
    /// would hold them), not its whole owner.
    pub(super) fn retained_bytes(&self, length: usize, width: usize, slice: bool) -> usize {
        let cached = if self.terminated.get().is_null() {
            0
        } else {
            (length + 1) * width
        };
        if slice {
            return (length + 1) * width + cached;
        }
        // SAFETY: the live prefix traces its initialized backing header.
        let capacity = unsafe { (*self.owner.cast::<Backing>()).capacity };
        size_of::<Backing>() + capacity * width + cached
    }

    #[inline]
    pub(super) const fn units(&self) -> *const u8 {
        self.units
    }

    /// A shared slice's owner.
    #[inline]
    pub(super) fn owner(&self) -> Gc<Str> {
        // SAFETY: a slice's owner is a live `Str` it traces, set before publication.
        unsafe { Gc::from_header(ptr::NonNull::new_unchecked(self.owner).cast()) }
    }
}

impl Str {
    /// Byte offset, relative to the prefix descriptor (at [`Self::DATA_OFFSET`]), of the
    /// immutable pointer to the first canonical unit of an out-of-line string.
    pub const PREFIX_UNITS_OFFSET: usize = core::mem::offset_of!(Prefix, units);

    #[inline]
    pub(super) fn prefix(&self) -> &Prefix {
        debug_assert!(!self.has_inline_units());
        // SAFETY: only `append` and `share` set PREFIX_FLAG, on an initialized, aligned
        // Prefix tail.
        unsafe { &*self.tail().cast::<Prefix>() }
    }

    /// Whether this string shares another string's units ([`SLICE`]).
    #[inline]
    pub const fn is_slice(&self) -> bool {
        self.state.get() & SLICE != 0
    }
}

/// Append two Latin-1 strings on an existing, not-yet-full backing. The fresh
/// descriptor has a fixed size, independent of how much of the backing it exposes.
#[inline(always)]
pub(super) fn reuse_narrow(
    rt: &mut Rt, left: Gc<Str>, right: Gc<Str>, length: usize, ascii: bool,
) -> Option<PyResult<Value>> {
    // A shared slice's owner is a `Str`, not an append buffer.
    if left.is_slice() {
        return None;
    }
    let backing = left.prefix().owner.cast::<Backing>();
    // SAFETY: the live left prefix traces a fully initialized backing.
    let header = unsafe { &*backing };
    let units = left.prefix().units;
    let start = Backing::offset(backing, units, 1);
    let at = start + len(left);
    if header.used.get() != at || start + length > header.capacity {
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
            units,
            owner: backing.cast(),
            terminated: Cell::new(ptr::null_mut()),
        });
        crate::layout::copy_bytes(right.payload(), Backing::units(backing).add(at), len(right));
    }
    header.used.set(start + length);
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
    let previous = if !left.has_inline_units() && !left.is_slice() && left.width() == width {
        let backing = left.prefix().owner.cast::<Backing>();
        // SAFETY: `left` traces the buffer; its fields were initialized at creation.
        let (used, capacity) = unsafe { ((*backing).used.get(), (*backing).capacity) };
        let start = Backing::offset(backing, left.prefix().units, width);
        if used != start + len(left) {
            None
        } else if start + length <= capacity || grow_in_place(rt, backing, start + length, width) {
            Some((backing, start))
        } else {
            None
        }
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
            units: previous.map_or(ptr::null(), |(backing, start)| Backing::units(backing).add(start * width)),
            owner: previous.map_or(ptr::null_mut(), |(backing, _)| backing.cast()),
            terminated: Cell::new(ptr::null_mut()),
        });
    }
    result
        .state
        .set(result.state.get() | CONCAT | Str::PREFIX_FLAG);
    clear_utf16_index(result);
    let (backing, start) = if let Some(previous) = previous {
        previous
    } else {
        // `storage_size` already checked that `length` fits, including the larger
        // Str header and a terminator. Bound spare capacity without rounding overflow.
        let capacity = grown_capacity(length, width);
        let large = size_of::<Backing>() + capacity * width > gc::OWN_MAPPING_ABOVE;
        // A large buffer keeps room to prepend to its first string ([`prepend`]).
        let start = if large { FRONT_ROOM.min(grown_capacity(usize::MAX, width) - capacity) } else { 0 };
        let capacity = capacity + start;
        let bytes = size_of::<Backing>() + capacity * width;
        // A large buffer reserves room to grow in place ([`grow_in_place`]) for longer.
        let backing = if large {
            rt.growable_heap_buffer::<u8>(bytes)?
        } else {
            rt.heap_buffer::<u8>(bytes)?
        };
        let backing = backing.cast::<Backing>().as_ptr();
        // SAFETY: fresh 16-aligned heap buffer with room for header + payload; the string
        // (a native root across the allocation) publishes it at once, and the barrier
        // below covers a string promoted meanwhile.
        unsafe {
            backing.write(Backing {
                used: Cell::new(start),
                capacity,
                front: Cell::new(start),
            });
            (*tail).owner = backing.cast();
            (*tail).units = Backing::units(backing).add(start * width);
        }
        (backing, start)
    };
    if previous.is_none() {
        copy_into(result, 0, left);
    }
    fill(result, len(left));
    // SAFETY: only bytes beyond any previously published prefix were written. The new
    // string is nonempty. Finish its inline byte from the actual (possibly widened) units.
    unsafe {
        (*tail).first_byte = result.payload().read();
        (*backing).used.set(start + length);
    }
    rt.barrier(result);
    Ok(result.value(rt))
}

/// `left + right` for a `right` that starts the written units of a large append buffer with
/// room before them ([`FRONT_ROOM`]): `left`'s units are written just before `right`'s and
/// the result shares the buffer, instead of a copy of `right`. `length` is the joined
/// length, `maximum` the joined maximum code point. `None` when `right` is no such string
/// (the caller copies): a shared slice, a narrower buffer, the room is used up or another
/// string was already joined in front of `right`.
#[inline(never)]
pub(super) fn prepend(rt: &mut Rt, left: Gc<Str>, right: Gc<Str>, length: usize, maximum: u32) -> Option<PyResult<Value>> {
    let width = right.width();
    if right.is_slice() || super::width_for(maximum) != width {
        return None;
    }
    let backing = right.prefix().owner.cast::<Backing>();
    let n = len(left);
    // SAFETY: the live `right` traces its initialized backing.
    let front = unsafe { (*backing).front.get() };
    if Backing::offset(backing, right.prefix().units, width) != front || n > front {
        return None;
    }
    if let Err(error) = storage_size(rt, length, width) {
        return Some(Err(error));
    }
    let ty = rt.ty(BuiltinType::Str);
    let size = size_of::<Str>() + tail_size(false, length, width);
    // SAFETY: initialize both header fields and the traceable tail before allocating again.
    // The inputs remain native roots across allocation (GC rule G1); nothing but `prepend`
    // moves `front`, and the allocation runs no Python.
    let result = match unsafe { rt.alloc_uninit_fields::<Str, 0>(ty, size) } {
        Ok(result) => result,
        Err(error) => return Some(Err(error)),
    };
    init_fields(result, length, width, maximum < 128);
    let tail = result.tail().cast_mut().cast::<Prefix>();
    // SAFETY: aligned, freshly allocated tail, exclusively initialized before publication;
    // the `n` units before `front` are unwritten and inside the buffer.
    unsafe {
        tail.write(Prefix {
            first_byte: 0,
            units: Backing::units(backing).add((front - n) * width),
            owner: backing.cast(),
            terminated: Cell::new(ptr::null_mut()),
        });
    }
    result.state.set(result.state.get() | CONCAT | Str::PREFIX_FLAG);
    clear_utf16_index(result);
    copy_into(result, 0, left);
    // SAFETY: only the unwritten units before `front` were written; the string is nonempty.
    unsafe {
        (*tail).first_byte = result.payload().read();
        (*backing).front.set(front - n);
    }
    rt.barrier(result);
    Some(Ok(fresh_value(result)))
}

/// A new string of `length` units of code points up to `maximum`, written by `write`, in a
/// new append buffer with a mapping of its own: [`FRONT_ROOM`] before it, and address space
/// after it to grow in place ([`gc::Heap::alloc_growable_buffer`]). Joining more text in
/// front of it ([`prepend`]) or after it ([`append`]) then writes into the buffer rather
/// than copying the whole string again. For results too large to copy twice ([`gathers`]).
pub(super) fn gather(rt: &mut Rt, length: usize, maximum: u32, write: impl FnOnce(Gc<Str>)) -> PyResult<Value> {
    let width = super::width_for(maximum);
    storage_size(rt, length, width)?;
    let ty = rt.ty(BuiltinType::Str);
    let size = size_of::<Str>() + tail_size(false, length, width);
    // SAFETY: initialize both header fields and the traceable tail before allocating again
    // (a prefix with no backing yet is traced as none), as `append` does.
    let result = unsafe { rt.alloc_uninit_fields::<Str, 0>(ty, size)? };
    init_fields(result, length, width, maximum < 128);
    let tail = result.tail().cast_mut().cast::<Prefix>();
    // SAFETY: aligned, freshly allocated tail, exclusively initialized before publication.
    unsafe {
        tail.write(Prefix {
            first_byte: 0,
            units: ptr::null(),
            owner: ptr::null_mut(),
            terminated: Cell::new(ptr::null_mut()),
        });
    }
    result.state.set(result.state.get() | CONCAT | Str::PREFIX_FLAG);
    clear_utf16_index(result);
    let max_capacity = grown_capacity(usize::MAX, width);
    let start = FRONT_ROOM.min(max_capacity.saturating_sub(length));
    let capacity = start + length;
    let backing = rt
        .growable_heap_buffer::<u8>(size_of::<Backing>() + capacity * width)?
        .cast::<Backing>()
        .as_ptr();
    // SAFETY: fresh 16-aligned heap buffer with room for header + payload; the string (a
    // native root across the allocation) publishes it at once, and the barrier below
    // covers a string promoted meanwhile.
    unsafe {
        backing.write(Backing {
            used: Cell::new(start),
            capacity,
            front: Cell::new(start),
        });
        (*tail).owner = backing.cast();
        (*tail).units = Backing::units(backing).add(start * width);
    }
    write(result);
    // SAFETY: `write` initialized every unit of the nonempty string.
    unsafe {
        (*tail).first_byte = result.payload().read();
        (*backing).used.set(start + length);
    }
    rt.barrier(result);
    Ok(fresh_value(result))
}

/// Whether a new string of `length` units of `width` bytes is built by [`gather`]: whether
/// it is long enough for an append buffer with a mapping of its own.
#[inline(always)]
pub(super) const fn gathers(length: usize, width: usize) -> bool {
    length.saturating_mul(width) > gc::OWN_MAPPING_ABOVE
}

/// Whether [`prepend`] of `before` units in front of `text` (joined to code points up to
/// `maximum`) and appends after it write into `text`'s buffer: `text` is the latest
/// string of a buffer of the joined width, and either nothing goes before it or it starts
/// the written units of a buffer with room for `before` more.
pub(super) fn extends_in_place(text: Gc<Str>, before: usize, maximum: u32) -> bool {
    let width = text.width();
    if text.has_inline_units() || text.is_slice() || super::width_for(maximum) != width {
        return false;
    }
    let backing = text.prefix().owner.cast::<Backing>();
    let start = Backing::offset(backing, text.prefix().units, width);
    // SAFETY: the live `text` traces its initialized backing.
    let (used, front) = unsafe { ((*backing).used.get(), (*backing).front.get()) };
    used == start + len(text) && (before == 0 || (start == front && before <= front))
}

/// The capacity, in units of `width` bytes, of an append buffer for `length` units: half
/// as much again, for amortized appends, bounded so the byte size cannot overflow.
fn grown_capacity(length: usize, width: usize) -> usize {
    let max_capacity = (isize::MAX as usize - size_of::<Backing>()) / width;
    length.saturating_add(length / 2).min(max_capacity)
}

/// Grows the large append buffer `backing` to hold [`grown_capacity`] of `length` units in
/// place, when its mapping reserved the room: whether it did. Copying instead would leave
/// the old buffer behind, alive until a major collection while promoted strings still
/// name it. Only a buffer with a mapping of its own grows: a major collection can give its
/// pages back if only a short prefix stays alive ([`Prefix::trace`]); a smaller one is
/// copied, which bounds what a short prefix keeps to half again its length.
fn grow_in_place(rt: &mut Rt, backing: *mut Backing, length: usize, width: usize) -> bool {
    // `length` counts from the first unit slot, room before the first string included.
    let capacity = grown_capacity(length, width);
    let bytes = size_of::<Backing>() + capacity * width;
    if bytes <= gc::OWN_MAPPING_ABOVE {
        return false;
    }
    // SAFETY: the caller's string traces the live buffer, a non-null heap buffer.
    if !rt.try_grow_heap_buffer(unsafe { ptr::NonNull::new_unchecked(backing.cast::<u8>()) }, bytes) {
        return false;
    }
    // SAFETY: the buffer now holds `bytes`; only appends read its capacity.
    unsafe { (*backing).capacity = capacity };
    true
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

/// A new exact `str` of `length` units of `text` from `start` that shares them, of the
/// same `width` (which must be the canonical width of those units; `ascii` their flag).
/// The owner is `text`, or the owner `text` shares.
pub(super) fn share(rt: &mut Rt, text: Gc<Str>, start: usize, length: usize, ascii: bool) -> PyResult<Gc<Str>> {
    let width = text.width();
    let owner = if text.is_slice() { text.prefix().owner() } else { text };
    // SAFETY: `start + length` is within the payload; the payload never moves.
    let units = unsafe { text.payload().add(start * width) };
    let ty = rt.ty(BuiltinType::Str);
    let size = size_of::<Str>() + tail_size(false, length, width);
    // SAFETY: the fields and the traceable tail are initialized before allocating again.
    // `text`, which reaches `owner`, is a native root across the allocation (GC rule G1).
    let result = unsafe { rt.alloc_uninit::<Str>(ty, size)? };
    init_fields(result, length, width, ascii);
    // SAFETY: aligned, freshly allocated tail, exclusively initialized before publication;
    // `units` holds at least one initialized unit.
    unsafe {
        result.tail().cast_mut().cast::<Prefix>().write(Prefix {
            first_byte: units.read(),
            units,
            owner: owner.as_ptr().cast(),
            terminated: Cell::new(ptr::null_mut()),
        });
    }
    result.state.set(result.state.get() | SLICE | Str::PREFIX_FLAG);
    clear_utf16_index(result);
    rt.barrier(result);
    Ok(result)
}
