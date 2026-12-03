//! Immutable Python strings with canonical one-, two-, or four-byte storage.
//!
//! Payloads never move. Most are inline and zero-terminated; growing concatenations
//! can share immutable prefixes of an append-only buffer, and a long slice can share the
//! units of the string it was cut from ([`substring`]). A four-byte string also carries
//! a `UTF-16` lookup cache after its units or prefix ([`utf16`]).
//! Code-point iterators are lossless, including lone surrogates; diagnostic `Display`
//! replaces surrogates with U+FFFD. Unicode semantics come from the pinned `unicode`
//! database. Hashes are cached lazily, and only explicit interning enters the runtime's
//! weak table. Builtin encoding and all native string methods live in the submodules.

use core::hint::cold_path;
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};
use core::{cell::Cell, cmp::Ordering, fmt, mem::MaybeUninit, ptr, slice};

use abi::{GcHeader, ObjKind, Value};

use crate::layout::{copy_bytes, equal_bytes};
use crate::{BuiltinType, ErrArg, Exc, Gc, HeapObject, InstanceLayout, PyResult, Rt, Type};
use crate::{format as formatting, list, number, seqiter, slice as slicing};

mod accumulate;
/// Size and write trace-guarded numeric template operands directly into the result.
pub mod template;
mod case;
mod codecs;
mod fold_eq;
mod methods;
mod scalars;
mod search;
mod split;
mod utf16;

pub(crate) use codecs::name_capi;
pub use codecs::{builtin_utf8, encode, encode_builtin};
pub use case::change_case;
pub use fold_eq::{CaseMap, case_eq, latin1_case_eq, slice_eq};
pub(crate) use scalars::put_scalar;
pub use scalars::{lone_surrogate, to_well_formed, utf8_length, utf8_lossy_into};
pub use search::count_range;
pub use split::{join_parts, split_word_count, utf16_split};

pub use utf16::{
    affix as utf16_affix, contains as utf16_contains,
    extend_units as extend_utf16_units, find as utf16_find, from_units as from_utf16_units,
    layout as utf16_layout, point_at as utf16_point_at, slice as utf16_slice,
    substring as utf16_substring,
};
use utf16::Utf16Index;

// The width bits of a string wider than one byte per code unit (`state & 7` is 2 or 4).
const WIDE: u32 = 6;
const ASCII: u32 = 8;
const INTERNED: u32 = 16;
// Mark a binary concatenation so a repeatedly growing left operand can switch storage;
// a one-off concatenation, no matter how large, still gets a single inline allocation.
const CONCAT: u32 = 32;
// [`json_plain`] has been computed for this string; with it, `JSON_PLAIN` holds the answer.
// The content of a published string never changes, so the answer stays valid.
const JSON_CHECKED: u32 = 128;
const JSON_PLAIN: u32 = 256;
// Full default case mapping leaves this immutable string unchanged. Kept separately
// because a string containing no cased characters satisfies both conditions.
const LOWER_UNCHANGED: u32 = 512;
const UPPER_UNCHANGED: u32 = 1024;
// With `Str::PREFIX_FLAG`: the out-of-line units belong to another string, the owner the
// descriptor names, not to an append buffer ([`accumulate::share`]).
const SLICE: u32 = 2048;
// The high byte is slot index + 1 on the canonical interned special-method names.
// Zero on every other string (including a non-interned copy of a dunder).
const SLOT_SHIFT: u32 = 24;
const _: () = assert!(crate::Slot::COUNT <= u8::MAX as usize);

/// The immutable `str` family, followed by inline units or the descriptor of out-of-line
/// units (an append-buffer prefix or a shared slice).
#[repr(C)]
pub struct Str {
    header: GcHeader,
    hash: Cell<i64>,
    length: Cell<usize>,
    state: Cell<u32>,
    // Uses the former header padding. Zero for a BMP-only string, otherwise the
    // distance from the end to its only astral point; MAX if not known/simple.
    utf16_back: AtomicU32,
}

// SAFETY: repr(C), header first, all-zero fields valid. The representation bit selects
// the allocated tail size and whether the tail has GC buffers to trace.
unsafe impl HeapObject for Str {
    const KIND: ObjKind = ObjKind::Str;

    fn size(&self) -> usize {
        size_of::<Self>() + tail_size(self.has_inline_units(), self.length.get(), self.width())
    }

    fn trace(&self, tracer: &mut gc::Tracer) {
        if !self.has_inline_units() {
            self.prefix().trace(tracer, self.is_slice(), self.length.get(), self.width());
        }
    }
}

impl Str {
    /// Byte offset of the cached hash (`i64`, `-1` until computed), for compiled code.
    pub const HASH_OFFSET: usize = core::mem::offset_of!(Self, hash);
    /// Byte offset of the code-point count (`usize`), for compiled code.
    pub const LENGTH_OFFSET: usize = core::mem::offset_of!(Self, length);
    /// Byte offset of the state word (`u32`; bits 0-2 the unit width, 1, 2 or 4), for
    /// compiled code.
    pub const STATE_OFFSET: usize = core::mem::offset_of!(Self, state);
    /// State bit set for ASCII strings, for compiled byte kernels.
    pub const ASCII_FLAG: u32 = ASCII;
    /// Byte offset of the simple UTF-16 layout word; see [`Self::utf16_back()`].
    pub const UTF16_BACK_OFFSET: usize = core::mem::offset_of!(Self, utf16_back);
    /// A cache miss (also used for multiple astrals and unrepresentable distances).
    pub const UTF16_COMPLEX: u32 = u32::MAX;

    /// If known, the number of points from the unique astral through the end,
    /// or zero for all-BMP text. A published non-sentinel value never changes.
    #[inline]
    pub fn utf16_back(&self) -> Option<u32> {
        let back = self.utf16_back.load(Relaxed);
        (back != Self::UTF16_COMPLEX).then_some(back)
    }

    /// Byte offset of the first byte of the canonical payload (zero for an empty string).
    /// Only inline strings hold their *subsequent* code units here as well.
    pub const DATA_OFFSET: usize = size_of::<Self>();

    #[inline]
    fn width(&self) -> usize {
        (self.state.get() & 7).max(1) as usize
    }

    /// State bit for out-of-line units (an append-buffer prefix or a shared slice), for
    /// compiled code accessing inline units. Its units start at the pointer stored
    /// [`Self::PREFIX_UNITS_OFFSET`] past [`Self::DATA_OFFSET`]. Only strings of at least
    /// [`SHARE_MIN`] (64) units carry it.
    pub const PREFIX_FLAG: u32 = 64;

    /// Where a str subclass instance's trailing fields begin ([`crate::instance::FieldsAt`]):
    /// past its tail, whose size the state word's width and storage-kind bits (pinned) and,
    /// for inline units, the code-point count fix.
    #[must_use]
    pub fn fields_at(&self) -> crate::instance::FieldsAt {
        let bits = self.state.get() & Self::FIELDS_PIN_MASK;
        if self.has_inline_units() {
            return Self::inline_fields_at(bits);
        }
        crate::instance::FieldsAt {
            pin: Some(crate::instance::FieldsPin::word(Self::STATE_OFFSET, Self::FIELDS_PIN_MASK, bits)),
            ..crate::instance::FieldsAt::fixed(size_of::<Self>() + tail_size(false, 0, self.width()))
        }
    }

    /// The state bits [`Self::fields_at`] pins: the unit width and the storage kind.
    pub const FIELDS_PIN_MASK: u32 = 7 | Self::PREFIX_FLAG;

    /// [`Self::fields_at`] of a string with inline units whose pinned state bits are `bits`
    /// (a width of 0, 1, 2 or 4 and no [`Self::PREFIX_FLAG`]): `(length + 1) * width` unit
    /// bytes; four-byte text rounds them to a word and keeps its UTF-16 index after them.
    #[must_use]
    pub const fn inline_fields_at(bits: u32) -> crate::instance::FieldsAt {
        const { assert!(size_of::<Str>() % 8 == 0 && size_of::<Utf16Index>() % 8 == 0) };
        let width = if bits & 7 == 0 { 1 } else { (bits & 7) as usize };
        crate::instance::FieldsAt {
            pin: Some(crate::instance::FieldsPin::word(Self::STATE_OFFSET, Self::FIELDS_PIN_MASK, bits)),
            count: Some(crate::instance::FieldsCount { offset: Self::LENGTH_OFFSET, wide: true }),
            base: size_of::<Self>() + width,
            shift: width.trailing_zeros(),
            extra: if width == 4 { size_of::<Utf16Index>() } else { 0 },
        }
    }

    /// Whether code units can be indexed directly starting at [`Self::DATA_OFFSET`].
    #[inline]
    pub const fn has_inline_units(&self) -> bool {
        self.state.get() & Self::PREFIX_FLAG == 0
    }

    #[inline]
    const fn tail(&self) -> *const u8 {
        // SAFETY: every allocation includes a tail after the fixed prefix.
        unsafe { ptr::from_ref(self).cast::<u8>().add(size_of::<Self>()) }
    }

    #[inline(always)]
    fn payload(&self) -> *const u8 {
        if self.has_inline_units() {
            self.tail()
        } else {
            self.prefix().units()
        }
    }

    #[inline(always)]
    fn point(&self, index: usize) -> u32 {
        debug_assert!(index < self.length.get());
        // SAFETY: the payload is aligned for its width; `index` is initialized and in bounds.
        unsafe {
            match self.width() {
                1 => u32::from(*self.payload().add(index)),
                2 => u32::from(*self.payload().cast::<u16>().add(index)),
                _ => *self.payload().cast::<u32>().add(index),
            }
        }
    }

    pub(crate) fn mark_slot(&self, slot: crate::Slot) {
        debug_assert_ne!(self.state.get() & INTERNED, 0);
        self.state.set(self.state.get() | ((slot as u32 + 1) << SLOT_SHIFT));
    }

    /// Slot identity is assigned only to the permanently rooted `Rt::name` strings.
    #[inline]
    pub(crate) fn interned_slot(&self) -> Option<crate::Slot> {
        let id = (self.state.get() >> SLOT_SHIFT).wrapping_sub(1);
        crate::Slot::ALL.get(id as usize).copied()
    }

    /// Borrows the payload when it consists of one-byte code units.
    #[inline(always)]
    pub(crate) fn narrow(&self) -> Option<&[u8]> {
        if self.width() != 1 {
            return None;
        }
        // SAFETY: this owner's initialized prefix never moves or changes.
        Some(unsafe { slice::from_raw_parts(self.payload(), self.length.get()) })
    }

    /// Borrows the payload when it consists of two-byte (UCS-2) code units.
    pub(crate) fn ucs2(&self) -> Option<&[u16]> {
        if self.width() != 2 {
            return None;
        }
        // SAFETY: payload is 8-aligned, initialized, immutable, and holds `length` u16 units.
        Some(unsafe { slice::from_raw_parts(self.payload().cast::<u16>(), self.length.get()) })
    }

    /// Borrows the payload when it consists of four-byte (UCS-4) code units.
    #[inline(always)]
    pub(crate) fn ucs4(&self) -> Option<&[u32]> {
        if self.width() != 4 {
            return None;
        }
        // SAFETY: payload is 8-aligned, initialized, immutable, and holds `length` u32 units.
        Some(unsafe { slice::from_raw_parts(self.payload().cast::<u32>(), self.length.get()) })
    }

    /// Where a four-byte string's [`Utf16Index`] lives: the end of its [`tail_size`].
    const fn utf16_index_ptr(&self) -> *mut Utf16Index {
        let end = tail_size(self.has_inline_units(), self.length.get(), 4);
        // SAFETY: a four-byte allocation spans the whole tail (`storage_size`, `accumulate::append`).
        unsafe { self.tail().add(end - size_of::<Utf16Index>()).cast::<Utf16Index>().cast_mut() }
    }

    /// The units and [`Utf16Index`] of a four-byte string; `None` for a narrower one, whose
    /// code points are all in the BMP, so its `UTF-16` offsets are its code-point indices.
    fn utf16(&self) -> Option<(&[u32], &Utf16Index)> {
        let units = self.ucs4()?;
        // SAFETY: initialized when the string was allocated (zeroed or `clear_utf16_index`);
        // only atomics are written afterwards.
        Some((units, unsafe { &*self.utf16_index_ptr() }))
    }
}

/// Bytes after the fixed fields: the inline units and terminator, or the out-of-line units'
/// descriptor; a four-byte string's [`Utf16Index`] follows at the next 8-byte boundary.
const fn tail_size(inline: bool, length: usize, width: usize) -> usize {
    let units = if inline {
        (length + 1) * width
    } else {
        size_of::<accumulate::Prefix>()
    };
    if width == 4 {
        units.next_multiple_of(8) + size_of::<Utf16Index>()
    } else {
        units
    }
}

/// Empties the [`Utf16Index`] of a fresh four-byte string whose storage kind is set and
/// whose bytes were not zeroed.
fn clear_utf16_index(text: Gc<Str>) {
    if text.width() == 4 {
        // SAFETY: the unpublished allocation reserves the index there and nothing reads it yet.
        unsafe { text.utf16_index_ptr().write(Utf16Index::new()) };
    }
}

impl fmt::Display for Str {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // An ASCII string is its own UTF-8: one write instead of one per character.
        if self.state.get() & ASCII != 0
            && let Some(text) = self
                .narrow()
                .and_then(|units| core::str::from_utf8(units).ok())
        {
            return f.write_str(text);
        }
        for index in 0..self.length.get() {
            let mut encoded = [0; 4];
            let character =
                char::from_u32(self.point(index)).unwrap_or(char::REPLACEMENT_CHARACTER);
            f.write_str(character.encode_utf8(&mut encoded))?;
        }
        Ok(())
    }
}

/// An owning iterator over string code points, including lone surrogates.
#[derive(Clone, Debug)]
pub struct CodePoints {
    text: Gc<Str>,
    front: usize,
    back: usize,
}

impl Iterator for CodePoints {
    type Item = u32;
    fn next(&mut self) -> Option<u32> {
        if self.front == self.back {
            return None;
        }
        let value = self.text.point(self.front);
        self.front += 1;
        Some(value)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let length = self.back - self.front;
        (length, Some(length))
    }
}
impl DoubleEndedIterator for CodePoints {
    fn next_back(&mut self) -> Option<u32> {
        if self.front == self.back {
            return None;
        }
        self.back -= 1;
        Some(self.text.point(self.back))
    }
}
impl ExactSizeIterator for CodePoints {}
impl std::iter::FusedIterator for CodePoints {}

/// Iterate over code points while retaining the string owner.
pub fn code_points(text: Gc<Str>) -> CodePoints {
    CodePoints {
        text,
        front: 0,
        back: len(text),
    }
}

/// The shared one-character string at `index` of `text`, without allocating.
///
/// Returns `None` when `index` is out of range, the code point is above U+00FF, or the
/// shared one-character string does not exist yet; `text[index]` then takes the general
/// path. Never raises and never calls Python.
#[inline(always)]
pub fn char_at(rt: &Rt, text: Gc<Str>, index: usize) -> Option<Value> {
    if index >= len(text) {
        return None;
    }
    let cp = text.point(index);
    let item = *rt.shared.get().consts.latin1_chars.get(cp as usize)?;
    (!item.is_unbound()).then_some(item)
}

/// Return the code point at an in-bounds index.
pub fn code_point_at(text: Gc<Str>, index: usize) -> u32 {
    assert!(index < len(text), "string code point index out of bounds");
    text.point(index)
}

/// Number of `UTF-16` code units of `text` (`JavaScript`'s `.length`): its length when every
/// code point is in the BMP (canonical width 1 or 2), else one more per astral code point,
/// counted once ([`utf16`]).
#[inline]
pub fn utf16_len(text: Gc<Str>) -> usize {
    if let Some(back) = text.utf16_back() {
        return len(text) + usize::from(back != 0);
    }
    let (units, index) = text.utf16().expect("uncounted four-byte string");
    units.len() + utf16::astral_count(units, index, &text.utf16_back)
}

/// The `UTF-16` code unit at `index` of `text` (`JavaScript`'s `charCodeAt`), splitting astral
/// code points into surrogate pairs; `None` when `index` is out of range.
///
/// O(1) unless `text` holds an astral code point; then O(1) per step when walking it in
/// order ([`utf16`]).
#[inline]
pub fn utf16_unit_at(text: Gc<Str>, index: usize) -> Option<u16> {
    let Some((units, cache)) = text.utf16() else {
        return (index < len(text)).then(|| text.point(index) as u16);
    };
    let (at, low) = utf16::locate(units, cache, index)?;
    let cp = units[at];
    Some(if cp <= 0xFFFF {
        cp as u16
    } else if low {
        (0xDC00 | ((cp - 0x1_0000) & 0x3FF)) as u16
    } else {
        (0xD800 | ((cp - 0x1_0000) >> 10)) as u16
    })
}

/// The code point beginning at a `UTF-16` offset (`JavaScript`'s `codePointAt`).
///
/// A low surrogate at the requested offset is returned by itself. Costs as
/// [`utf16_unit_at`].
pub fn utf16_code_point_at(text: Gc<Str>, index: usize) -> Option<u32> {
    let count = len(text);
    let (at, point) = match text.utf16() {
        None if index >= count => return None,
        None => (index, text.point(index)),
        Some((units, cache)) => {
            let (at, low) = utf16::locate(units, cache, index)?;
            if low {
                return Some(0xDC00 | ((units[at] - 0x1_0000) & 0x3FF));
            }
            (at, units[at])
        }
    };
    if (0xD800..0xDC00).contains(&point) && at + 1 < count {
        let next = text.point(at + 1);
        if (0xDC00..0xE000).contains(&next) {
            return Some(0x1_0000 + ((point - 0xD800) << 10) + (next - 0xDC00));
        }
    }
    Some(point)
}

/// The one-unit string at `UTF-16` index `index` of `text` (`JavaScript`'s `text[index]`).
///
/// Returns a lone surrogate for half of an astral code point, or `None` when `index` is out
/// of range. Latin-1 units reuse the shared one-character strings.
pub fn utf16_char_at(rt: &mut Rt, text: Gc<Str>, index: usize) -> PyResult<Option<Value>> {
    let Some(unit) = utf16_unit_at(text, index) else {
        return Ok(None);
    };
    let cp = u32::from(unit);
    from_known(rt, &[cp], cp).map(Some)
}

/// The code point of a one-character string, `None` for any other length (no call, no
/// panic branch), for interpreter fast paths such as an inline `ord`.
#[inline(always)]
pub fn single_code_point(text: Gc<Str>) -> Option<u32> {
    if len(text) != 1 {
        return None;
    }
    let data = text.payload();
    // SAFETY: a one-character string holds one initialised unit of its width.
    Some(unsafe {
        match text.width() {
            1 => u32::from(data.read()),
            2 => u32::from(data.cast::<u16>().read()),
            _ => data.cast::<u32>().read(),
        }
    })
}

/// Return the number of code points.
#[inline]
pub fn len(text: Gc<Str>) -> usize {
    text.length.get()
}

/// A canonical decimal array index string (`"0"`, `"12"`, not `"01"`).
pub fn js_array_index(text: Gc<Str>) -> Option<usize> {
    let length = len(text);
    if length == 0 || length > 10 {
        return None;
    }
    let mut value = 0_u64;
    for (position, cp) in code_points(text).enumerate() {
        let digit = cp.checked_sub(u32::from(b'0')).filter(|d| *d < 10)?;
        if position == 0 && digit == 0 && length > 1 {
            return None;
        }
        value = value * 10 + u64::from(digit);
    }
    (value < u64::from(u32::MAX)).then_some(value as usize)
}

/// Return whether every code point is ASCII.
#[inline]
pub fn is_ascii(text: Gc<Str>) -> bool {
    text.state.get() & ASCII != 0
}

/// Return whether every code point is printable ASCII other than `"` and `\`, so a JSON
/// encoder copies the string between quotes unchanged in any escaping mode.
///
/// Computed on the first call and remembered in the string, like its hash: an object's
/// property names are encoded again for every object that has them.
#[inline]
pub fn json_plain(text: Gc<Str>) -> bool {
    let state = text.state.get();
    if state & JSON_CHECKED != 0 {
        return state & JSON_PLAIN != 0;
    }
    json_plain_scan(text, state)
}

#[cold]
fn json_plain_scan(text: Gc<Str>, state: u32) -> bool {
    let plain = state & ASCII != 0
        && text
            .narrow()
            .is_some_and(|units| units.iter().all(|&unit| crate::json::plain(u32::from(unit))));
    text.state
        .set(state | JSON_CHECKED | if plain { JSON_PLAIN } else { 0 });
    plain
}

/// The text of an ASCII string without NUL, borrowed: how codec and error-handler names are
/// matched without copying them. `None` for any other string, which takes the general path.
pub(crate) fn ascii_name(text: &Gc<Str>) -> Option<&str> {
    let units = text
        .narrow()
        .filter(|units| is_ascii(*text) && !units.contains(&0))?;
    core::str::from_utf8(units).ok()
}

/// Return whether the string is the result of a concatenation (later appends may extend its
/// buffer in place) rather than flat text from a literal, a slice or a conversion.
pub fn is_concatenation(text: Gc<Str>) -> bool {
    text.state.get() & (CONCAT | Str::PREFIX_FLAG) != 0
}

/// Return whether the string is an entry in the runtime's weak intern table.
#[inline]
pub fn is_interned(text: Gc<Str>) -> bool {
    text.state.get() & INTERNED != 0
}

/// Return the number of entries currently held by the runtime's weak intern table.
pub fn interned_count(rt: &Rt) -> usize {
    rt.shared.get().interned.count()
}

/// Allocate unpublished zero-filled string storage sized for `length` and `maximum`.
pub(crate) fn allocation(
    rt: &mut Rt,
    ty: Gc<Type>,
    length: usize,
    maximum: u32,
) -> PyResult<Gc<Str>> {
    let width = width_for(maximum);
    let size = storage_size(rt, length, width)?;
    let text = rt.alloc::<Str>(ty, size)?;
    init_fields(text, length, width, maximum < 128);
    Ok(text)
}

/// [`allocation`] of an exact `str` without clearing the payload, for constructors that
/// copy or write every code unit before anything else reads the string; the terminator
/// is written here. Inlined into each caller (substring, concatenation, join and the
/// formatters), where the width and often the length are known.
#[inline(always)]
pub(crate) fn unfilled_allocation(rt: &mut Rt, length: usize, maximum: u32) -> PyResult<Gc<Str>> {
    unfilled_with_width(rt, length, width_for(maximum), maximum < 128)
}

/// A fresh exact ASCII `str` of `length` units, every one written by `write` (given exactly
/// `length` bytes) before the string is published.
#[inline(always)]
pub(crate) fn fresh_ascii(
    rt: &mut Rt,
    length: usize,
    write: impl FnOnce(&mut [u8]),
) -> PyResult<Value> {
    let text = unfilled_with_width(rt, length, 1, true)?;
    // SAFETY: the fresh, unpublished width-1 payload holds `length` units.
    write(unsafe { slice::from_raw_parts_mut(text.payload().cast_mut(), length) });
    Ok(fresh_value(text))
}

/// As `unfilled_allocation`, when the code-unit width and ASCII flag are already known.
#[inline(always)]
fn unfilled_with_width(rt: &mut Rt, length: usize, width: usize, ascii: bool) -> PyResult<Gc<Str>> {
    let size = storage_size(rt, length, width)?;
    let ty = rt.ty(BuiltinType::Str);
    // SAFETY: the collector reads only `length` and `state`, written below before anything
    // can allocate; the payload is written by the caller before the string is published.
    let text = unsafe { rt.alloc_uninit_fields::<Str, 0>(ty, size)? };
    init_inline_fields(text, length, width, ascii);
    clear_utf16_index(text);
    // SAFETY: the terminator unit lies within the allocation sized above, aligned for its
    // width (the payload is 8-aligned).
    unsafe {
        let terminator = text.payload().cast_mut().add(length * width);
        match width {
            1 => terminator.write(0),
            2 => terminator.cast::<u16>().write(0),
            _ => terminator.cast::<u32>().write(0),
        }
    }
    Ok(text)
}

const fn width_for(maximum: u32) -> usize {
    if maximum <= 255 {
        1
    } else if maximum <= 65535 {
        2
    } else {
        4
    }
}

/// Allocation size for `length` code units of `width` bytes, or `MemoryError` if too large.
#[inline]
fn storage_size(rt: &mut Rt, length: usize, width: usize) -> PyResult<usize> {
    length
        .checked_add(1)
        .and_then(|n| n.checked_mul(width))
        .and_then(|n| match width {
            4 => n.checked_next_multiple_of(8)?.checked_add(size_of::<Utf16Index>()),
            _ => Some(n),
        })
        .and_then(|n| n.checked_add(size_of::<Str>()))
        .filter(|&size| isize::try_from(size).is_ok())
        .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))
}

/// Writes the fields of a fresh string in place, without reading the possibly uncleared
/// old bytes.
#[inline(always)]
fn init_fields(text: Gc<Str>, length: usize, width: usize, ascii: bool) {
    let fields = text.as_ptr();
    let state = width as u32 | if ascii { ASCII } else { 0 };
    // SAFETY: `text` is a fresh, unpublished allocation of at least `size_of::<Str>()` bytes.
    unsafe {
        (&raw mut (*fields).hash).write(Cell::new(-1));
        (&raw mut (*fields).length).write(Cell::new(length));
        (&raw mut (*fields).state).write(Cell::new(state));
        let back = if width == 4 { Str::UTF16_COMPLEX } else { 0 };
        (&raw mut (*fields).utf16_back).write(AtomicU32::new(back));
    }
}

/// Initializes and certifies a fresh exact `str` with permanent inline units.
/// A subclass can have trailing fields and is allocated separately; the immutable builtin
/// does not allow reassignment of `__class__`. Appending or sharing creates a separate
/// prefix or slice object, leaving these units
/// inline. The hash, intern state and UTF-16 index contain only numeric metadata; the
/// intern table owns its pointers separately. Only the header's type is a GC edge.
#[inline(always)]
fn init_inline_fields(text: Gc<Str>, length: usize, width: usize, ascii: bool) {
    init_fields(text, length, width, ascii);
    // SAFETY: both callers pass an unpublished exact str with inline units and no
    // trailing fields. No allocation can have changed its fresh collector flags.
    unsafe { (*text.header_ptr().as_ptr()).set_flags(abi::GcFlags::NO_FIELDS) };
}

fn write_point(text: Gc<Str>, index: usize, cp: u32) {
    debug_assert!(index < len(text));
    // SAFETY: called only while constructing a string, within its writable range.
    // For a shared backing that range is strictly beyond all published prefixes.
    unsafe {
        let data = text.payload().cast_mut();
        match text.width() {
            1 => data.add(index).write(cp as u8),
            2 => data.cast::<u16>().add(index).write(cp as u16),
            _ => data.cast::<u32>().add(index).write(cp),
        }
    }
}

/// Appends the code points of `text` to `points`; width-1 strings take a vectorisable loop.
pub(crate) fn push_points(points: &mut Vec<u32>, text: Gc<Str>) {
    match text.narrow() {
        Some(units) => points.extend(units.iter().map(|&unit| u32::from(unit))),
        None => points.extend(code_points(text)),
    }
}

/// Copy into a writable range of a new, sufficiently wide string without allocating.
/// In shared storage the source and destination ranges must be disjoint.
#[inline(always)]
pub(crate) fn copy_into(target: Gc<Str>, start: usize, source: Gc<Str>) {
    debug_assert!(start + len(source) <= len(target));
    let width = target.width();
    if width == source.width() {
        // Both inline (every str but an accumulated prefix): one flag test for the pair.
        let (from, to) = if (target.state.get() | source.state.get()) & Str::PREFIX_FLAG == 0 {
            (source.tail(), target.tail())
        } else {
            (source.payload(), target.payload())
        };
        // SAFETY: both ranges are in bounds. A shared target is written only beyond
        // its previous frontier, disjoint even from a source with the same backing.
        unsafe { copy_bytes(from, to.cast_mut().add(start * width), len(source) * width) };
    } else {
        convert_range(target, start, source, 0, len(source));
    }
}

/// Convert a range into unpublished storage. Dispatch once, not once per code point.
fn convert_range(target: Gc<Str>, at: usize, source: Gc<Str>, start: usize, count: usize) {
    // SAFETY: callers reserve count disjoint, aligned units at each offset. For a
    // narrowing copy the target's canonical maximum bounds every selected point.
    unsafe {
        let width = target.width();
        let src = source.payload().add(start * source.width());
        let dst = target.payload().cast_mut().add(at * width);
        macro_rules! convert {
            ($from:ty, $to:ty) => {{
                for (i, &unit) in slice::from_raw_parts(src.cast::<$from>(), count).iter().enumerate() {
                    dst.cast::<$to>().add(i).write(unit as $to);
                }
            }};
        }
        match (source.width(), width) {
            (1, 2) => convert!(u8, u16),
            (1, 4) => convert!(u8, u32),
            (2, 4) => convert!(u16, u32),
            (2, 1) => convert!(u16, u8),
            (4, 2) => convert!(u32, u16),
            (4, 1) => convert!(u32, u8),
            _ => unreachable!("unequal canonical widths"),
        }
    }
}

/// Construct from BMP code points (not a UTF-16 decoder): surrogate code
/// points are preserved. `maximum` is the largest unit in `points`.
fn from_bmp(rt: &mut Rt, points: &[u16], maximum: u32) -> PyResult<Value> {
    if points.len() <= 1 {
        return match points.first() {
            Some(&unit) => from_known(rt, &[u32::from(unit)], u32::from(unit)),
            None => from_known(rt, &[], 0),
        };
    }
    let result = unfilled_allocation(rt, points.len(), maximum)?;
    // SAFETY: the fresh target holds this many units; maximum determines their width.
    unsafe {
        let dst = result.payload().cast_mut();
        if maximum <= 255 {
            for (i, &unit) in points.iter().enumerate() { dst.add(i).write(unit as u8); }
        } else {
            ptr::copy_nonoverlapping(points.as_ptr(), dst.cast::<u16>(), points.len());
        }
    }
    Ok(result.value(rt))
}

/// Construct from BMP code points without joining surrogate halves.
pub fn from_bmp_code_points(rt: &mut Rt, units: &[u16]) -> PyResult<Value> {
    from_bmp(rt, units, u32::from(units.iter().copied().max().unwrap_or(0)))
}

/// Decode contiguous UTF-16 input. A BMP-only slice may already have the
/// destination's representation; keep lone halves, and decode actual pairs.
pub fn from_utf16_slice(rt: &mut Rt, units: &[u16]) -> PyResult<Value> {
    let maximum = u32::from(units.iter().copied().max().unwrap_or(0));
    if maximum < 0xd800 || !units.windows(2).any(|p|
        is_high_surrogate(u32::from(p[0])) && is_low_surrogate(u32::from(p[1])))
    {
        return from_bmp(rt, units, maximum);
    }
    from_utf16_units(rt, || units.iter().copied())
}

fn from_known(rt: &mut Rt, points: &[u32], maximum: u32) -> PyResult<Value> {
    if points.is_empty() && !rt.shared.get_mut().consts.empty_str.is_unbound() {
        return Ok(rt.shared.get_mut().consts.empty_str);
    }
    if points.len() == 1 && maximum < 256 {
        let cached = rt.shared.get_mut().consts.latin1_chars[maximum as usize];
        if !cached.is_unbound() {
            return Ok(cached);
        }
    }
    let text = unfilled_allocation(rt, points.len(), maximum)?;
    let data = text.payload().cast_mut();
    // SAFETY: the fresh unpublished payload holds `points.len()` units of the width chosen
    // for `maximum`, which bounds every point.
    unsafe {
        match text.width() {
            1 => {
                for (index, &cp) in points.iter().enumerate() {
                    data.add(index).write(cp as u8);
                }
            }
            2 => {
                for (index, &cp) in points.iter().enumerate() {
                    data.cast::<u16>().add(index).write(cp as u16);
                }
            }
            _ => ptr::copy_nonoverlapping(points.as_ptr(), data.cast::<u32>(), points.len()),
        }
    }
    Ok(text.value(rt))
}

/// Construct an exact string from code points, allowing lone surrogates.
pub fn from_code_points(rt: &mut Rt, points: &[u32]) -> PyResult<Value> {
    let maximum = points.iter().copied().max().unwrap_or(0);
    if maximum > 0x10_FFFF {
        return Err(rt.raise(Exc::ValueError, "chr() arg not in range(0x110000)"));
    }
    from_known(rt, points, maximum)
}

/// Construct a string from a stream whose size and largest code point are already known,
/// writing directly into its compact storage.
///
/// The caller must yield exactly `length` code points with the stated maximum (including
/// for strings containing lone surrogates).
pub fn from_sized_code_points(
    rt: &mut Rt,
    length: usize,
    maximum: u32,
    mut points: impl Iterator<Item = u32>,
) -> PyResult<Value> {
    assert!(maximum <= 0x10_ffff);
    if length == 0 {
        return from_known(rt, &[], 0);
    }
    if length == 1 {
        return from_known(rt, &[maximum], maximum);
    }
    let text = unfilled_allocation(rt, length, maximum)?;
    for index in 0..length {
        let cp = points.next().expect("short code-point stream");
        assert!(cp <= maximum);
        write_point(text, index, cp);
    }
    Ok(text.value(rt))
}

/// Copy selected source ranges and optional following code points into one compact string.
///
/// # Safety
/// `pieces` must describe exactly `length` code points, all at most `maximum`.
/// `single_astral`, if given, is the position of the sole astral point in the result.
/// The source is rooted across the allocation.
#[inline]
pub unsafe fn from_sized_spans(
    rt: &mut Rt,
    source: Gc<Str>,
    length: usize,
    maximum: u32,
    single_astral: Option<usize>,
    pieces: &[(core::ops::Range<usize>, Option<u32>)],
) -> PyResult<Value> {
    if length <= 1 {
        let cp = pieces.iter().find_map(|(range, following)| {
            if range.is_empty() { *following } else { Some(code_point_at(source, range.start)) }
        });
        return match cp {
            Some(cp) => from_known(rt, &[cp], cp),
            None => from_known(rt, &[], 0),
        };
    }
    let text = unfilled_allocation(rt, length, maximum)?;
    let width = text.width();
    let same_width = width == source.width();
    let data = source.payload();
    let output = text.payload().cast_mut();
    let mut at = 0;
    for (range, following) in pieces {
        if !range.is_empty() {
            if same_width {
                // SAFETY: the source range and destination span are in bounds by the
                // caller's contract. The new allocation cannot alias the source.
                unsafe { copy_bytes(data.add(range.start * width), output.add(at * width), range.len() * width) };
            } else {
                convert_range(text, at, source, range.start, range.len());
            }
            at += range.len();
        }
        if let Some(cp) = *following {
            write_point(text, at, cp);
            at += 1;
        }
    }
    debug_assert_eq!(at, length);
    if let Some(astral) = single_astral
        && let Ok(back) = u32::try_from(length - astral)
    {
        text.utf16_back.store(back, Relaxed);
    }
    Ok(text.value(rt))
}

/// Construct an ASCII string by filling unpublished, initially zeroed code units in place.
///
/// The closure receives no runtime access and must fill only ASCII bytes; a non-ASCII
/// byte returns `SystemError` without publishing the string. Impossible lengths raise
/// `MemoryError`. Empty and single-character results reuse their shared singletons;
/// newly allocated strings are unhashed and uninterned, while reused singletons retain
/// their existing metadata. Validation uses the standard slice's word-at-a-time ASCII check.
pub fn from_ascii_fn(rt: &mut Rt, length: usize, fill: impl FnOnce(&mut [u8])) -> PyResult<Value> {
    match length {
        0 => {
            fill(&mut []);
            from_known(rt, &[], 0)
        }
        1 => {
            let mut unit = [0];
            fill(&mut unit);
            if !unit.is_ascii() {
                return Err(rt.raise(
                    Exc::SystemError,
                    "from_ascii_fn() fill produced non-ASCII bytes",
                ));
            }
            let cp = u32::from(unit[0]);
            from_known(rt, &[cp], cp)
        }
        _ => {
            let result = allocation(rt, rt.ty(BuiltinType::Str), length, 127)?;
            // SAFETY: this fresh unpublished width-1 allocation has `length` zeroed
            // payload bytes. The exclusive view excludes its terminator and no other
            // payload view exists; the closure cannot borrow this runtime.
            let units = unsafe { slice::from_raw_parts_mut(result.payload().cast_mut(), length) };
            fill(units);
            if !units.is_ascii() {
                return Err(rt.raise(
                    Exc::SystemError,
                    "from_ascii_fn() fill produced non-ASCII bytes",
                ));
            }
            Ok(result.value(rt))
        }
    }
}

/// The high bit of every byte of a word.
const HIGH_BITS: u64 = 0x8080_8080_8080_8080;

/// The little-endian word of the eight bytes of `bytes` at `index`, if eight remain.
#[inline(always)]
fn word_at(bytes: &[u8], index: usize) -> Option<u64> {
    bytes
        .get(index..)?
        .first_chunk::<8>()
        .map(|word| u64::from_le_bytes(*word))
}

/// The code-point bound of UTF-8 text whose largest byte is `top`: the lead bytes give the
/// width class without decoding (C4 starts U+0100, F0 starts U+10000).
const fn utf8_bound(top: u8) -> u32 {
    if top >= 0xF0 {
        0x10_FFFF
    } else if top >= 0xC4 {
        0xFFFF
    } else if top >= 0x80 {
        0xFF
    } else {
        127
    }
}

/// The code points of valid UTF-8 `bytes` and the code-point bound of its widest character.
///
/// Words of eight ASCII bytes are skipped; in the others the characters are the bytes that
/// do not continue one (`10xxxxxx`), counted and classified eight at a time.
fn utf8_extent(bytes: &[u8]) -> (usize, u32) {
    const LOW_BITS: u64 = 0x7F7F_7F7F_7F7F_7F7F;
    let (words, rest) = bytes.as_chunks::<8>();
    let (mut continuations, mut seen, mut wide, mut astral) = (0, 0, 0, 0);
    let mut tally = |word: u64| {
        let high = word & HIGH_BITS;
        seen |= high;
        // Bit 7 set and bit 6 clear; the shift brings each byte's bit 6 up to its bit 7.
        let continuing = (high & !(word << 1)) >> 7;
        continuations += (continuing.wrapping_mul(0x0101_0101_0101_0101) >> 56) as usize;
        // C4..FF: bit 7 set and the low seven bits at least 0x44 (the sums never carry).
        wide |= ((word & LOW_BITS) + 0x3C3C_3C3C_3C3C_3C3C) & high;
        // F0..FF: bits 7 to 4 set.
        astral |= high & (word << 1) & (word << 2) & (word << 3);
    };
    for word in words {
        let word = u64::from_le_bytes(*word);
        if word & HIGH_BITS != 0 {
            tally(word);
        }
    }
    let mut last = [0; 8];
    last[..rest.len()].copy_from_slice(rest);
    tally(u64::from_le_bytes(last));
    let top = if astral != 0 {
        0xF0
    } else if wide != 0 {
        0xC4
    } else if seen != 0 {
        0x80
    } else {
        0
    };
    (bytes.len() - continuations, utf8_bound(top))
}

/// Validates UTF-8 like `core::str::from_utf8`: the end of the valid prefix, its code points
/// and their bound, when the input is valid or ends inside a sequence that is valid so far;
/// `None` at the first invalid sequence. Words of eight ASCII bytes are skipped whole.
fn utf8_scan(bytes: &[u8]) -> Option<(usize, usize, u32)> {
    let (mut index, mut length, mut top) = (0, 0, 0u8);
    while index < bytes.len() {
        if let Some(word) = word_at(bytes, index) {
            let high = word & HIGH_BITS;
            if high == 0 {
                index += 8;
                length += 8;
                continue;
            }
            let ascii = (high.trailing_zeros() / 8) as usize;
            index += ascii;
            length += ascii;
        }
        let lead = bytes[index];
        if lead < 0x80 {
            index += 1;
            length += 1;
            continue;
        }
        // The sequence width and the range of its second byte (Unicode Table 3-7).
        let (width, second) = match lead {
            0xC2..=0xDF => (2, 0x80..=0xBF),
            0xE0 => (3, 0xA0..=0xBF),
            0xE1..=0xEC | 0xEE..=0xEF => (3, 0x80..=0xBF),
            0xED => (3, 0x80..=0x9F),
            0xF0 => (4, 0x90..=0xBF),
            0xF1..=0xF3 => (4, 0x80..=0xBF),
            0xF4 => (4, 0x80..=0x8F),
            _ => return None,
        };
        let sequence = &bytes[index..bytes.len().min(index + width)];
        if !sequence.get(1).is_none_or(|unit| second.contains(unit))
            || sequence.iter().skip(2).any(|&unit| unit & 0xC0 != 0x80)
        {
            return None;
        }
        if sequence.len() < width {
            break;
        }
        top = top.max(lead);
        length += 1;
        index += width;
    }
    Some((index, length, utf8_bound(top)))
}

/// Decodes UTF-8 `bytes` in one validating pass and one copy.
///
/// Returns the string and the number of bytes consumed; `Ok(None)` when `bytes` hold an
/// invalid sequence, or end inside one and `partial` is false: the caller's general decoder
/// then reports the error. With `partial`, a final sequence the input cuts short is left
/// unconsumed.
pub fn decode_utf8(rt: &mut Rt, bytes: &[u8], partial: bool) -> PyResult<Option<(Value, usize)>> {
    let Some((end, length, maximum)) = utf8_scan(bytes) else {
        return Ok(None);
    };
    if end < bytes.len() && !partial {
        return Ok(None);
    }
    // SAFETY: `utf8_scan` validated `bytes[..end]` as complete UTF-8 sequences.
    let text = unsafe { core::str::from_utf8_unchecked(&bytes[..end]) };
    Ok(Some((build_utf8(rt, text, length, maximum)?, end)))
}

/// Construct an exact string from UTF-8, using the narrowest canonical storage.
pub fn from_str(rt: &mut Rt, input: &str) -> PyResult<Value> {
    let (length, maximum) = if input.is_ascii() {
        (input.len(), 127)
    } else {
        utf8_extent(input.as_bytes())
    };
    build_utf8(rt, input, length, maximum)
}

/// [`from_str`] once the code points of `input` and their bound are known.
fn build_utf8(rt: &mut Rt, input: &str, length: usize, maximum: u32) -> PyResult<Value> {
    if input.is_empty() {
        return from_known(rt, &[], 0);
    }
    let bytes = input.as_bytes();
    if length == 1 {
        let cp = if maximum < 128 {
            u32::from(bytes[0])
        } else {
            u32::from(input.chars().next().expect("one character"))
        };
        if cp < 256 {
            return from_known(rt, &[cp], cp);
        }
    }
    let text = unfilled_allocation(rt, length, maximum)?;
    let data = text.payload().cast_mut();
    // SAFETY: the fresh unpublished payload holds `length` units of the width chosen for
    // `maximum`, which bounds every character of `input`.
    unsafe {
        if maximum < 128 {
            ptr::copy_nonoverlapping(input.as_ptr(), data, input.len());
        } else {
            match text.width() {
                1 => write_narrow_utf8(data, length, bytes),
                2 => write_wide_from_utf8(data.cast::<u16>(), bytes),
                _ => write_wide_from_utf8(data.cast::<u32>(), bytes),
            }
        }
    }
    Ok(text.value(rt))
}

/// [`from_str`] when the caller has counted the code points of `input` and knows the
/// largest: no scan of `input`.
///
/// # Safety
/// `input` holds exactly `length` characters, the largest of them `maximum`: the storage is
/// sized and its width chosen from these.
pub unsafe fn from_str_extent(rt: &mut Rt, input: &str, length: usize, maximum: u32) -> PyResult<Value> {
    debug_assert_eq!(utf8_extent(input.as_bytes()), (length, utf8_bound_of(maximum)));
    build_utf8(rt, input, length, maximum)
}

/// The width-class bound [`utf8_extent`] reports for the largest code point `maximum`.
const fn utf8_bound_of(maximum: u32) -> u32 {
    match maximum {
        0..0x80 => 127,
        0x80..0x100 => 0xFF,
        0x100..0x1_0000 => 0xFFFF,
        _ => 0x10_FFFF,
    }
}

/// Writes the characters of the UTF-8 `bytes` as two- or four-byte units, eight ASCII bytes
/// at a time where they come in a word.
///
/// # Safety
///
/// `data` must be writable and aligned for one unit per character of `bytes`, valid UTF-8
/// whose characters all fit a `U`.
unsafe fn write_wide_from_utf8<U: From<u16> + TryFrom<u32>>(data: *mut U, bytes: &[u8]) {
    let (mut index, mut written) = (0, 0);
    while index < bytes.len() {
        if let Some(word) = word_at(bytes, index)
            && word & HIGH_BITS == 0
        {
            // SAFETY: eight ASCII characters remain, so eight units are writable.
            unsafe {
                for (offset, &byte) in word.to_le_bytes().iter().enumerate() {
                    data.add(written + offset).write(U::from(u16::from(byte)));
                }
            }
            index += 8;
            written += 8;
            continue;
        }
        let lead = u32::from(bytes[index]);
        let continuation = |offset: usize| u32::from(bytes[index + offset] & 0x3F);
        let (point, width) = if lead < 0x80 {
            (lead, 1)
        } else if lead < 0xE0 {
            (((lead & 0x1F) << 6) | continuation(1), 2)
        } else if lead < 0xF0 {
            (((lead & 0x0F) << 12) | (continuation(1) << 6) | continuation(2), 3)
        } else {
            let point = ((lead & 0x07) << 18) | (continuation(1) << 12) | (continuation(2) << 6) | continuation(3);
            (point, 4)
        };
        let Ok(unit) = U::try_from(point) else {
            unreachable!("a character wider than the storage")
        };
        // SAFETY: one unit per character, and a character remains.
        unsafe { data.add(written).write(unit) };
        index += width;
        written += 1;
    }
}

/// Writes the `length` characters of UTF-8 `bytes`, all below U+0100, as Latin-1 units:
/// eight bytes stored whole while eight units remain (their ASCII prefix is kept), each
/// other character ASCII or C2/C3 and one more byte.
///
/// # Safety
///
/// `data` must be writable for `length` bytes, and `bytes` must be valid UTF-8 of `length`
/// characters below U+0100.
unsafe fn write_narrow_utf8(data: *mut u8, length: usize, bytes: &[u8]) {
    let (mut index, mut written) = (0, 0);
    while index < bytes.len() {
        if written + 8 <= length
            && let Some(word) = word_at(bytes, index)
        {
            // SAFETY: eight of the `length` writable units remain.
            unsafe {
                let target = data.add(written).cast::<[u8; 8]>();
                target.write_unaligned(word.to_le_bytes());
            }
            let high = word & HIGH_BITS;
            let ascii = if high == 0 {
                8
            } else {
                (high.trailing_zeros() / 8) as usize
            };
            index += ascii;
            written += ascii;
            if high == 0 {
                continue;
            }
        }
        let lead = bytes[index];
        let (unit, width) = if lead < 0x80 {
            (lead, 1)
        } else {
            (((lead & 0x03) << 6) | (bytes[index + 1] & 0x3F), 2)
        };
        // SAFETY: one unit per character, and a character remains.
        unsafe { data.add(written).write(unit) };
        index += width;
        written += 1;
    }
}

/// The units of `units` from U+0080 (two UTF-8 bytes each).
fn high_units(units: &[u8]) -> usize {
    use core::simd::{Simd, num::SimdUint};
    let (vectors, tail) = units.as_chunks::<32>();
    let (words, rest) = tail.as_chunks::<8>();
    let mut count = rest.iter().filter(|&&unit| unit >= 0x80).count();
    for word in words {
        let high = u64::from_le_bytes(*word) & HIGH_BITS;
        count += ((high >> 7).wrapping_mul(0x0101_0101_0101_0101) >> 56) as usize;
    }
    for vector in vectors {
        count += usize::from((Simd::from_array(*vector) >> Simd::splat(7)).reduce_sum());
    }
    count
}

/// Construct an exact string from Latin-1 code units (each byte is its code point).
pub fn from_latin1(rt: &mut Rt, units: &[u8]) -> PyResult<Value> {
    match units {
        [] => return from_known(rt, &[], 0),
        &[unit] => return from_known(rt, &[u32::from(unit)], u32::from(unit)),
        _ => {}
    }
    let maximum = if units.is_ascii() { 127 } else { 255 };
    let text = unfilled_allocation(rt, units.len(), maximum)?;
    // SAFETY: new width-1 allocation with exactly `units.len()` payload bytes.
    unsafe { ptr::copy_nonoverlapping(units.as_ptr(), text.payload().cast_mut(), units.len()) };
    Ok(text.value(rt))
}

/// A Latin-1 dictionary key. Reuse a live interned spelling (e.g. a bytecode
/// property name); otherwise cache the hash the next dictionary probe will need.
pub fn from_latin1_key(rt: &mut Rt, units: &[u8]) -> PyResult<Value> {
    let hash = crate::hashing::hash_bytes(rt, units);
    if let Some(key) = crate::intern::find_latin1(rt, units, hash) {
        return Ok(key);
    }
    let value = from_latin1(rt, units)?;
    Gc::<Str>::exact(value).expect("Latin-1 string").hash.set(hash);
    Ok(value)
}

/// Construct an exact string from bytes the caller knows to be ASCII, without scanning them.
///
/// # Safety
/// Every byte of `units` is ASCII: the string records an ASCII flag that its readers trust.
pub unsafe fn from_ascii_unchecked(rt: &mut Rt, units: &[u8]) -> PyResult<Value> {
    debug_assert!(units.is_ascii());
    match units {
        [] => return from_known(rt, &[], 0),
        &[unit] => return from_known(rt, &[u32::from(unit)], u32::from(unit)),
        _ => {}
    }
    let text = unfilled_allocation(rt, units.len(), 127)?;
    // SAFETY: new width-1 allocation with exactly `units.len()` payload bytes.
    unsafe { ptr::copy_nonoverlapping(units.as_ptr(), text.payload().cast_mut(), units.len()) };
    Ok(text.value(rt))
}

/// An 8 KiB table of roots covers all nonnegative one- to three-digit decimal strings
/// with power-of-two capacity; entries above nine are filled only when used.
pub const SMALL_INT_STRS: usize = 1024;

/// The decimal spelling of `value` as an exact str: its digits are counted, then written
/// straight into the allocation two per division (no scratch buffer, no copy).
///
/// Values below [`SMALL_INT_STRS`] share one immutable str each, created on first use, which
/// must never be written in place. Language-level digit limits are the caller's.
pub fn from_i64(rt: &mut Rt, value: i64) -> PyResult<Value> {
    let cached = usize::try_from(value).ok().filter(|&value| value < SMALL_INT_STRS);
    if let Some(index) = cached {
        let shared = rt.shared.get().consts.small_int_strs[index];
        if !shared.is_unbound() {
            return Ok(shared);
        }
    }
    let magnitude = value.unsigned_abs();
    let length = decimal_count(magnitude) + usize::from(value < 0);
    let text = unfilled_allocation(rt, length, 127)?;
    // SAFETY: the fresh, unpublished width-1 payload holds `length` units.
    unsafe { write_decimal(text.payload().cast_mut(), length, magnitude, value < 0) };
    let result = fresh_value(text);
    if let Some(index) = cached {
        rt.shared.get_mut().consts.small_int_strs[index] = result;
    }
    Ok(result)
}

/// JavaScript `padStart`/`padEnd`: `text` with `missing` UTF-16 units of the cyclic
/// repetition of the nonempty `fill` before it (`at_start`) or after it. `None` when that
/// could form a surrogate pair the stored code points do not hold already (the used part of
/// `fill` has astral or surrogate units, or `text` stores a joinable pair as two points), for
/// the caller's UTF-16 path. The caller keeps both strings rooted.
pub fn padded(
    rt: &mut Rt,
    text: Gc<Str>,
    fill: Gc<Str>,
    missing: usize,
    at_start: bool,
) -> Option<PyResult<Value>> {
    assert!(len(fill) != 0);
    let used = len(fill).min(missing);
    if let Some(pattern) = fill.narrow()
        && let Some(padded) = padded_latin1(rt, text, pattern, missing, at_start)
    {
        return Some(padded);
    }
    let mut fill_maximum = 0;
    for index in 0..used {
        let cp = fill.point(index);
        if cp > 0xFFFF || (0xD800..0xE000).contains(&cp) {
            return None;
        }
        fill_maximum = fill_maximum.max(cp);
    }
    if text.width() != 1 && decoded_points(text).count() != len(text) {
        return None;
    }
    let Some(length) = len(text).checked_add(missing) else {
        return Some(Err(rt.raise(Exc::MemoryError, "string too long")));
    };
    let result = match unfilled_allocation(rt, length, maximum_for(text).max(fill_maximum)) {
        Ok(result) => result,
        Err(raised) => return Some(Err(raised)),
    };
    let (fill_at, text_at) = if at_start { (0, missing) } else { (len(text), 0) };
    copy_into(result, text_at, text);
    fill_pattern(result, fill_at, fill, missing);
    Some(Ok(result.value(rt)))
}

/// [`padded`] for Latin-1 `text` and a nonempty Latin-1 `pattern` (numbers padded with
/// spaces or zeros); `None` when `text` is wider. Every unit is a code point below the
/// surrogates, so no pair can form, and the result is Latin-1, ASCII when `text` and the
/// used part of `pattern` are. The caller keeps `text` rooted.
#[inline]
pub fn padded_latin1(
    rt: &mut Rt,
    text: Gc<Str>,
    pattern: &[u8],
    missing: usize,
    at_start: bool,
) -> Option<PyResult<Value>> {
    assert!(!pattern.is_empty());
    let bytes = text.narrow()?;
    let Some(length) = bytes.len().checked_add(missing) else {
        return Some(Err(rt.raise(Exc::MemoryError, "string too long")));
    };
    let ascii = is_ascii(text) && pattern[..pattern.len().min(missing)].is_ascii();
    let result = match unfilled_with_width(rt, length, 1, ascii) {
        Ok(result) => result,
        Err(raised) => return Some(Err(raised)),
    };
    let (fill_at, text_at) = if at_start { (0, missing) } else { (bytes.len(), 0) };
    write_latin1(result, text_at, bytes);
    if let [unit] = pattern {
        fill_point(result, fill_at, u32::from(*unit), missing);
    } else {
        for offset in (0..missing).step_by(pattern.len()) {
            write_latin1(result, fill_at + offset, &pattern[..pattern.len().min(missing - offset)]);
        }
    }
    Some(Ok(result.value(rt)))
}

fn receiver(value: Value) -> Gc<Str> {
    Gc::downcast(value).expect("str descriptor validated receiver")
}

/// Return an exact string, copying subclass storage without invoking Python.
pub(crate) fn exact(rt: &mut Rt, text: Gc<Str>) -> PyResult<Value> {
    if text.ty() == rt.ty(BuiltinType::Str) {
        return Ok(text.value(rt));
    }
    fresh_copy(rt, text)
}

/// A distinct exact string with the source's canonical representation. In particular this
/// does not reuse an exact input or a single-character singleton.
pub fn fresh_copy(rt: &mut Rt, text: Gc<Str>) -> PyResult<Value> {
    let copy = unfilled_allocation(rt, len(text), maximum_for(text))?;
    // SAFETY: distinct live allocations of equal payload size; immutable source.
    unsafe {
        ptr::copy_nonoverlapping(
            text.payload(),
            copy.payload().cast_mut(),
            len(text) * text.width(),
        );
    };
    Ok(copy.value(rt))
}

/// Mark a canonical weak-table entry as interned.
pub(crate) fn mark_interned(text: Gc<Str>, hash: i64) {
    text.hash.set(hash);
    text.state.set(text.state.get() | INTERNED);
}

/// Return the code-point upper bound represented by the string's canonical width and ASCII flag.
pub(crate) fn maximum_for(text: Gc<Str>) -> u32 {
    if is_ascii(text) {
        127
    } else {
        match text.width() {
            1 => 255,
            2 => 65535,
            _ => 0x10_FFFF,
        }
    }
}

/// A slice of at least this many units may share its source's units ([`shares`]).
const SHARE_MIN: usize = 64;
/// A shared slice covers at least `1 / SHARE_RATIO` of its owner's units, so it keeps
/// alive at most `SHARE_RATIO` times the units it holds (plus the owner's header). Cutting
/// successive suffixes or tokens off one string therefore shares until the rest is an
/// eighth of the original, then copies it once and shares from that copy: linear overall.
const SHARE_RATIO: usize = 8;

/// Whether a `length`-unit slice of `text` of the same canonical width shares its units
/// instead of copying them. The owner a ratio is measured against is the string whose
/// storage would be kept alive: `text`, or the owner `text` itself shares.
#[inline]
fn shares(text: Gc<Str>, length: usize) -> bool {
    length >= SHARE_MIN && {
        let owner = if text.is_slice() { len(text.prefix().owner()) } else { len(text) };
        length.saturating_mul(SHARE_RATIO) >= owner
    }
}

/// Return the narrowest substring at code-point offsets `start..end`.
///
/// Requires `start <= end <= len(text)` and panics otherwise. Empty ranges return
/// the canonical empty string; a nonempty full range reuses an exact builtin
/// string, while subclasses are copied into an exact `str`. A long proper range of the
/// source's own canonical width shares its units ([`shares`]); other proper ranges copy
/// directly into one allocation, without an intermediate buffer.
pub fn substring(rt: &mut Rt, text: Gc<Str>, start: usize, end: usize) -> PyResult<Value> {
    assert!(
        start <= end && end <= len(text),
        "substring range out of bounds"
    );
    if start == end {
        return Ok(rt.shared.get_mut().consts.empty_str);
    }
    if let Some(units) = text.narrow() {
        return narrow_substring(rt, text, units, start, end);
    }
    if start == 0 && end == len(text) {
        return exact(rt, text);
    }
    if end - start == 1 {
        let cp = text.point(start);
        return from_known(rt, &[cp], cp);
    }
    let result = if let Some(units) = text.ucs2() {
        let points = &units[start..end];
        let maximum = u32::from(*points.iter().max().expect("nonempty range"));
        if maximum > 255 && shares(text, points.len()) {
            return accumulate::share(rt, text, start, points.len(), false).map(fresh_value);
        }
        from_bmp(rt, points, maximum)
    } else {
        let points = &text.ucs4().expect("wide string")[start..end];
        let maximum = *points.iter().max().expect("nonempty range");
        if maximum > 0xFFFF && shares(text, points.len()) {
            return accumulate::share(rt, text, start, points.len(), false).map(fresh_value);
        }
        from_known(rt, points, maximum)
    };
    core::hint::black_box(text); // roots the borrowed prefix or inline payload across allocation
    result
}

/// [`substring`] of a width-1 string whose code units are `units`, for `start <= end <=
/// units.len()`: empty and one-character results are the shared singletons, the full range
/// is [`exact`], and anything else is one allocation and one copy. Always inlined: its
/// callers cut many short pieces in a loop, where a call per piece costs as much as the copy.
#[inline(always)]
fn narrow_substring(
    rt: &mut Rt,
    text: Gc<Str>,
    units: &[u8],
    start: usize,
    end: usize,
) -> PyResult<Value> {
    let part = &units[start..end];
    match part.len() {
        0 => return Ok(rt.shared.get_mut().consts.empty_str),
        length if length == units.len() => return exact(rt, text),
        1 => {
            let cached = rt.shared.get_mut().consts.latin1_chars[usize::from(part[0])];
            if !cached.is_unbound() {
                return Ok(cached);
            }
        }
        _ => {}
    }
    // A Latin-1 slice is ASCII or not; one word-at-a-time pass decides.
    let ascii = is_ascii(text) || part.is_ascii();
    if shares(text, part.len()) {
        return accumulate::share(rt, text, start, part.len(), ascii).map(fresh_value);
    }
    let maximum = if ascii { 127 } else { 255 };
    let result = unfilled_allocation(rt, part.len(), maximum)?;
    write_latin1(result, 0, part);
    Ok(result.value(rt))
}

/// A new exact width-1 string of `length` code units, which `fill` writes before the string
/// is published; empty and one-character results are the shared singletons.
///
/// `maximum` below 128 marks the result ASCII, so `fill` must then write only ASCII units;
/// otherwise at least one unit it writes must be at or above 128.
#[inline]
fn narrow_with(
    rt: &mut Rt,
    length: usize,
    maximum: u32,
    fill: impl FnOnce(&mut [MaybeUninit<u8>]),
) -> PyResult<Value> {
    // SAFETY: the internal case-conversion kernels initialize every unit and know the
    // character range of their output.
    unsafe {
        from_latin1_fill(rt, length, |output| {
            fill(output);
            maximum < 128
        })
    }
}

/// Build an exact Latin-1 string in one allocation, determining its ASCII flag while
/// writing. Empty and one-character strings reuse their shared singletons.
///
/// # Safety
/// `fill` must initialize every unit and return whether all the bytes it wrote are ASCII.
#[inline]
pub unsafe fn from_latin1_fill(
    rt: &mut Rt,
    length: usize,
    fill: impl FnOnce(&mut [MaybeUninit<u8>]) -> bool,
) -> PyResult<Value> {
    if length <= 1 {
        let mut unit = [MaybeUninit::new(0)];
        fill(&mut unit[..length]);
        if length == 0 {
            return from_known(rt, &[], 0);
        }
        // SAFETY: initialised above and written by `fill`.
        let cp = u32::from(unsafe { unit[0].assume_init() });
        return from_known(rt, &[cp], cp);
    }
    let text = unfilled_allocation(rt, length, 255)?;
    // SAFETY: the fresh, unpublished width-1 payload holds `length` units before its
    // terminator, and this is its only view.
    let units = unsafe {
        slice::from_raw_parts_mut(text.payload().cast_mut().cast::<MaybeUninit<u8>>(), length)
    };
    let ascii = fill(units);
    if ascii {
        text.state.set(1 | ASCII);
    }
    debug_assert_eq!(
        // SAFETY: `fill` wrote every unit.
        unsafe { slice::from_raw_parts(text.payload(), length) }.is_ascii(),
        ascii
    );
    Ok(text.value(rt))
}

/// Fill a fresh string with the same code-unit width and ASCII status as `source`.
///
/// # Safety
/// `fill` must initialize exactly `length` units without allocating on this runtime.
/// It must leave the representation canonical: the widest code point must keep
/// the source's width and ASCII status.
#[inline]
pub unsafe fn from_same_width_fill(
    rt: &mut Rt,
    source: Gc<Str>,
    length: usize,
    fill: impl FnOnce(*mut u8),
) -> PyResult<Value> {
    let text = unfilled_with_width(rt, length, source.width(), is_ascii(source))?;
    fill(text.payload().cast_mut());
    Ok(fresh_value(text))
}

/// Copies code points `start..end` of `source` to offset `at` of a fresh, unpublished
/// target wide enough for them, which may be wider or narrower than the source.
#[inline]
fn copy_range(target: Gc<Str>, at: usize, source: Gc<Str>, start: usize, end: usize) {
    debug_assert!(start <= end && end <= len(source) && at + (end - start) <= len(target));
    if target.width() == source.width() {
        // SAFETY: both ranges lie within their payloads. A shared backing is written
        // only beyond its old frontier, disjoint even from a source on that backing.
        unsafe {
            copy_bytes(
                source.payload().add(start * source.width()),
                target.payload().cast_mut().add(at * target.width()),
                (end - start) * source.width(),
            );
        }
    } else {
        convert_range(target, at, source, start, end - start);
    }
}

struct Builder {
    points: Vec<u32>,
    maximum: u32,
}
impl Builder {
    const fn new() -> Self {
        Self {
            points: Vec::new(),
            maximum: 0,
        }
    }
    fn reserve(&mut self, rt: &mut Rt, additional: usize) -> PyResult<()> {
        self.points
            .try_reserve(additional)
            .map_err(|_| rt.raise(Exc::MemoryError, ErrArg::Empty))
    }
    fn push(&mut self, rt: &mut Rt, cp: u32) -> PyResult<()> {
        if self.points.len() == self.points.capacity() {
            self.reserve(rt, 1)?;
        }
        self.maximum = self.maximum.max(cp);
        self.points.push(cp);
        Ok(())
    }
    fn extend(&mut self, rt: &mut Rt, points: impl IntoIterator<Item = u32>) -> PyResult<()> {
        let points = points.into_iter();
        self.reserve(rt, points.size_hint().0)?;
        for cp in points {
            self.push(rt, cp)?;
        }
        Ok(())
    }
    fn finish(self, rt: &mut Rt) -> PyResult<Value> {
        from_known(rt, &self.points, self.maximum)
    }
}

/// Return the cached hash, if hashing has already occurred.
#[inline]
pub fn cached_hash(text: Gc<Str>) -> Option<i64> {
    let hash = text.hash.get();
    (hash != -1).then_some(hash)
}

/// Compute and cache `SipHash-1-3` with the runtime's key, reserving -1.
#[inline]
pub fn hash(rt: &Rt, text: Gc<Str>) -> i64 {
    if let Some(value) = cached_hash(text) {
        return value;
    }
    compute_hash(rt, text)
}

/// Hashes the payload and caches the result.
#[cold]
fn compute_hash(rt: &Rt, text: Gc<Str>) -> i64 {
    // SAFETY: the immutable payload contains len * width initialized bytes.
    let data = unsafe { slice::from_raw_parts(text.payload(), len(text) * text.width()) };
    let value = crate::hashing::hash_bytes(rt, data);
    text.hash.set(value);
    value
}

/// Hash canonical payload bytes, also used to probe static ASCII intern spellings.
pub(crate) fn siphash13(data: &[u8], key: [u64; 2]) -> u64 {
    let mut state = [
        0x736F6D6570736575 ^ key[0],
        0x646F72616E646F6D ^ key[1],
        0x6C7967656E657261 ^ key[0],
        0x7465646279746573 ^ key[1],
    ];
    let (chunks, remainder) = data.as_chunks::<8>();
    for chunk in chunks {
        let word = u64::from_le_bytes(*chunk);
        state[3] ^= word;
        sipround(&mut state);
        state[0] ^= word;
    }
    let last = ((data.len() as u64) << 56) | tail_word(remainder);
    state[3] ^= last;
    sipround(&mut state);
    state[0] ^= last;
    state[2] ^= 255;
    for _ in 0..3 {
        sipround(&mut state);
    }
    state.into_iter().fold(0, |a, b| a ^ b)
}

/// The 0 to 7 bytes of `tail` as a little-endian word, from at most three loads instead of a
/// byte loop: two overlapping 4-byte words for 4 to 7 bytes (an overlapping byte lands in the
/// same place from both), the first, middle and last byte for 1 to 3.
#[inline(always)]
fn tail_word(tail: &[u8]) -> u64 {
    let n = tail.len();
    if let (Some(low), Some(high)) = (tail.first_chunk::<4>(), tail.last_chunk::<4>()) {
        let low = u64::from(u32::from_le_bytes(*low));
        let high = u64::from(u32::from_le_bytes(*high));
        return low | (high << ((n - 4) * 8));
    }
    match (tail.first(), tail.get(n / 2), tail.last()) {
        (Some(&first), Some(&middle), Some(&last)) => {
            u64::from(first)
                | (u64::from(middle) << (n / 2 * 8))
                | (u64::from(last) << ((n - 1) * 8))
        }
        _ => 0,
    }
}

const fn sipround(v: &mut [u64; 4]) {
    v[0] = v[0].wrapping_add(v[1]);
    v[1] = v[1].rotate_left(13);
    v[1] ^= v[0];
    v[0] = v[0].rotate_left(32);
    v[2] = v[2].wrapping_add(v[3]);
    v[3] = v[3].rotate_left(16);
    v[3] ^= v[2];
    v[0] = v[0].wrapping_add(v[3]);
    v[3] = v[3].rotate_left(21);
    v[3] ^= v[0];
    v[2] = v[2].wrapping_add(v[1]);
    v[1] = v[1].rotate_left(17);
    v[1] ^= v[2];
    v[2] = v[2].rotate_left(32);
}

/// Appends the UTF-8 encoding of `text` to `output`, sized exactly up front.
///
/// `None` when `text` holds a surrogate (the encoder's error handling decides then; nothing is written),
/// `Some(Err)` when `output` cannot grow.
pub fn utf8_into(
    text: Gc<Str>,
    output: &mut Vec<u8>,
) -> Option<Result<(), std::collections::TryReserveError>> {
    fn wide<U: Copy + Into<u32>>(
        units: &[U],
        output: &mut Vec<u8>,
    ) -> Option<Result<(), std::collections::TryReserveError>> {
        let (size, surrogate) = scalars::wide_extent(units);
        if surrogate {
            return None;
        }
        if let Err(error) = output.try_reserve(size) {
            return Some(Err(error));
        }
        let start = output.len();
        // SAFETY: `size` bytes are reserved after `start`; surrogate-free units write
        // exactly the bytes `wide_extent` counts before `set_len`.
        unsafe {
            let written = scalars::write_wide_utf8(units, output.as_mut_ptr().add(start));
            debug_assert_eq!(written, size);
            output.set_len(start + size);
        }
        Some(Ok(()))
    }
    let length = len(text);
    match text.width() {
        1 => {
            let units = text.narrow().expect("width-1 units");
            if is_ascii(text) {
                if let Err(error) = output.try_reserve(length) {
                    return Some(Err(error));
                }
                output.extend_from_slice(units);
                return Some(Ok(()));
            }
            let size = length + high_units(units);
            if let Err(error) = output.try_reserve(size) {
                return Some(Err(error));
            }
            let start = output.len();
            let (mut index, mut written) = (0, 0);
            // SAFETY: `size` bytes are reserved after `start`, and every unit writes the
            // bytes `size` counts for it. A whole word stored where eight units remain stays
            // within the bytes those units account for; only its ASCII prefix is kept, the
            // rest is overwritten. All `size` bytes are written before `set_len`.
            unsafe {
                let out = output.as_mut_ptr().add(start);
                while index < units.len() {
                    if let Some(word) = word_at(units, index) {
                        let target = out.add(written).cast::<[u8; 8]>();
                        target.write_unaligned(word.to_le_bytes());
                        let high = word & HIGH_BITS;
                        let ascii = if high == 0 {
                            8
                        } else {
                            (high.trailing_zeros() / 8) as usize
                        };
                        index += ascii;
                        written += ascii;
                        if high == 0 {
                            continue;
                        }
                    }
                    let unit = units[index];
                    if unit < 0x80 {
                        out.add(written).write(unit);
                        written += 1;
                    } else {
                        out.add(written).write(0xC0 | (unit >> 6));
                        out.add(written + 1).write(0x80 | (unit & 63));
                        written += 2;
                    }
                    index += 1;
                }
                debug_assert_eq!(written, size);
                output.set_len(start + written);
            }
        }
        2 => return wide(text.ucs2().expect("width-2 units"), output),
        _ => return wide(text.ucs4().expect("width-4 units"), output),
    }
    Some(Ok(()))
}

/// The code units of a width-1 (Latin-1) string; `None` for a wider one. The string is
/// immutable and its storage never moves, so the view stays valid while `text` is held.
#[inline]
pub fn narrow_units(text: &Gc<Str>) -> Option<&[u8]> {
    text.narrow()
}

/// The code units of a width-2 (UCS-2) string; `None` for other widths.
#[inline]
pub fn ucs2_units(text: &Gc<Str>) -> Option<&[u16]> {
    text.ucs2()
}

/// The code units of a width-4 (UCS-4) string; `None` for other widths.
#[inline]
pub fn ucs4_units(text: &Gc<Str>) -> Option<&[u32]> {
    text.ucs4()
}

/// Writes Latin-1 `units` at code-point offset `start` of a fresh, unpublished width-1
/// string.
#[inline]
pub(crate) fn write_latin1(target: Gc<Str>, start: usize, units: &[u8]) {
    debug_assert!(target.width() == 1 && start + units.len() <= len(target));
    // SAFETY: in bounds of the unpublished payload, which nothing else views.
    unsafe {
        copy_bytes(
            units.as_ptr(),
            target.payload().cast_mut().add(start),
            units.len(),
        );
    }
}

/// Writes `count` copies of the Latin-1 `unit` at offset `start` of a fresh, unpublished
/// width-1 string.
#[inline]
pub(crate) fn fill_latin1(target: Gc<Str>, start: usize, unit: u8, count: usize) {
    debug_assert!(target.width() == 1 && start + count <= len(target));
    // SAFETY: as for `write_latin1`.
    unsafe {
        target
            .payload()
            .cast_mut()
            .add(start)
            .write_bytes(unit, count);
    }
}

/// Writes ASCII `units` at code-point offset `start` of a fresh, unpublished string of any
/// width.
#[inline]
pub(crate) fn write_ascii(target: Gc<Str>, start: usize, units: &[u8]) {
    if target.width() == 1 {
        write_latin1(target, start, units);
    } else {
        for (offset, &unit) in units.iter().enumerate() {
            write_point(target, start + offset, u32::from(unit));
        }
    }
}

/// Writes `count` copies of `cp` at offset `start` of a fresh, unpublished string wide
/// enough for `cp`.
#[inline]
pub(crate) fn fill_point(target: Gc<Str>, start: usize, cp: u32, count: usize) {
    debug_assert!(start + count <= len(target));
    // SAFETY: the run lies inside the unpublished payload, aligned for its width (the
    // payload is 8-aligned), which nothing else views.
    unsafe {
        let data = target.payload().cast_mut();
        match target.width() {
            1 => {
                // Short runs (the usual padding) as fixed-size moves rather than a `memset`.
                let pattern = [cp as u8; 16];
                match pattern.get(..count) {
                    Some(run) => copy_bytes(run.as_ptr(), data.add(start), count),
                    None => data.add(start).write_bytes(cp as u8, count),
                }
            }
            2 => slice::from_raw_parts_mut(data.cast::<u16>().add(start), count).fill(cp as u16),
            _ => slice::from_raw_parts_mut(data.cast::<u32>().add(start), count).fill(cp),
        }
    }
}

/// Writes `count` code points cycling through the nonempty `pattern` from its first, at
/// offset `start` of a fresh, unpublished string wide enough for them: one period, then
/// doubling copies of the written prefix.
pub(crate) fn fill_pattern(target: Gc<Str>, start: usize, pattern: Gc<Str>, count: usize) {
    let period = len(pattern).min(count);
    if period <= 1 {
        if period == 1 {
            fill_point(target, start, pattern.point(0), count);
        }
        return;
    }
    copy_range(target, start, pattern, 0, period);
    let width = target.width();
    // SAFETY: the run lies inside the unpublished payload and its first period is written.
    unsafe {
        repeat_prefix(
            target.payload().cast_mut().add(start * width),
            period * width,
            count * width,
        );
    }
}

/// Copies the first `count` code points of `source` to offset `start` of a fresh,
/// unpublished string wide enough for them.
pub(crate) fn copy_prefix_into(target: Gc<Str>, start: usize, source: Gc<Str>, count: usize) {
    copy_range(target, start, source, 0, count);
}

/// The code unit at `index` of a width-1 (Latin-1) string: `None` for a wider string,
/// `Some(None)` past its end.
#[inline(always)]
#[expect(
    clippy::option_option,
    reason = "the outer `None` is a guard miss, the inner one exhaustion; the caller chains both"
)]
pub(crate) fn latin1_unit(text: Gc<Str>, index: usize) -> Option<Option<u8>> {
    let units = text.narrow()?;
    Some(units.get(index).copied())
}

/// Compare string contents without invoking Python.
#[inline]
pub fn eq(left: Gc<Str>, right: Gc<Str>) -> bool {
    if left == right {
        return true;
    }
    if len(left) != len(right) || left.width() != right.width() {
        return false;
    }
    let (a, b) = (left.hash.get(), right.hash.get());
    if a != -1 && b != -1 && a != b {
        return false;
    }
    // Same length and width (checked above): compare the raw units.
    // SAFETY: both payloads hold `len * width` initialised bytes.
    unsafe { equal_bytes(left.payload(), right.payload(), len(left) * left.width()) }
}

/// [`eq`]'s answer when both payloads are at most 16 bytes, for interpreter fast paths
/// that must not call: `None` when either payload is longer.
///
/// Compares identity, length, width and the payload bytes one by one (no library call, no
/// panic branch).
#[inline(always)]
pub fn eq_short(left: Gc<Str>, right: Gc<Str>) -> Option<bool> {
    if left == right {
        return Some(true);
    }
    let width = left.width();
    let bytes = len(left).wrapping_mul(width);
    let other_bytes = len(right).wrapping_mul(right.width());
    if bytes > 16 || other_bytes > 16 {
        return None;
    }
    if len(left) != len(right) || width != right.width() {
        return Some(false);
    }
    let (a, b) = (left.payload(), right.payload());
    let mut index = 0;
    while index < bytes {
        // SAFETY: both payloads hold `len * width` initialised bytes and `index` is below
        // that count.
        if unsafe { a.add(index).read() != b.add(index).read() } {
            return Some(false);
        }
        index += 1;
    }
    Some(true)
}

/// Compare strings in Unicode code-point order without invoking Python.
pub fn compare(left: Gc<Str>, right: Gc<Str>) -> Ordering {
    if let (Some(a), Some(b)) = (left.narrow(), right.narrow()) {
        // Strings sharing their first unit (slices and prefixes of one text) agree up to
        // the shorter one.
        if ptr::eq(a.as_ptr(), b.as_ptr()) {
            return a.len().cmp(&b.len());
        }
        return a.cmp(b);
    }
    code_points(left).cmp(code_points(right))
}

/// Compare exact JavaScript strings in ECMAScript's UTF-16 code-unit order.
#[inline]
pub fn compare_utf16(left: Gc<Str>, right: Gc<Str>) -> Ordering {
    if left.width() <= 2 && right.width() <= 2 {
        return compare(left, right);
    }
    utf16::compare(left, right)
}

/// Compare a concatenation of exact strings with `other` without allocating.
///
/// Equality uses the representation an ordinary join would publish; ordering uses
/// UTF-16 units. In equality mode, only `Ordering::Equal` is meaningful.
#[inline]
pub fn compare_concat_utf16(parts: &[Gc<Str>], other: Gc<Str>, equality: bool) -> Ordering {
    if let Some(mut remaining) = other.narrow()
        && parts.iter().all(|text| text.width() == 1)
    {
        for &part in parts {
            let bytes = part.narrow().expect("width-1 piece");
            let n = remaining.len().min(bytes.len());
            let order = bytes[..n].cmp(&remaining[..n]);
            if !order.is_eq() { return order; }
            if bytes.len() > n { return Ordering::Greater; }
            remaining = &remaining[n..];
        }
        return 0.cmp(&remaining.len());
    }
    if !equality {
        return parts.iter().copied().flat_map(utf16::units).cmp(utf16::units(other));
    }
    let parts = || parts.iter().copied().filter(|&text| len(text) != 0);
    let points = parts().flat_map(code_points);
    if sequence_joins_surrogates(parts()) {
        return if other.width() == 4 {
            decode_points(points).cmp(code_points(other))
        } else {
            Ordering::Greater
        };
    }
    match parts().map(|text| text.width()).max().unwrap_or(1).cmp(&other.width()) {
        Ordering::Equal => points.cmp(code_points(other)),
        different => different,
    }
}

/// Whether `point` is a high (leading) surrogate.
const fn is_high_surrogate(point: u32) -> bool {
    matches!(point, 0xD800..=0xDBFF)
}

/// Whether `point` is a low (trailing) surrogate.
const fn is_low_surrogate(point: u32) -> bool {
    matches!(point, 0xDC00..=0xDFFF)
}

/// Whether no adjacent stored surrogate halves still need decoding. A string supplied
/// by Python can contain both halves as separate code points.
#[inline]
pub fn utf16_decoded(text: Gc<Str>) -> bool {
    if text.width() == 1 || len(text) < 2 { return true; }
    let mut previous = false;
    for point in code_points(text) {
        if previous && is_low_surrogate(point) { return false; }
        previous = is_high_surrogate(point);
    }
    true
}

/// Whether JavaScript's concatenation of `left` then `right` forms a surrogate pair across
/// the boundary: `left` ends with a lone high surrogate and `right` starts with a lone low
/// one.
///
/// JS strings are UTF-16, so that pair is one astral code point; Python keeps both code
/// points. O(1); Latin-1 text never holds a surrogate.
#[inline]
pub fn joins_surrogates(left: Gc<Str>, right: Gc<Str>) -> bool {
    if left.width() == 1 || right.width() == 1 {
        return false;
    }
    let (l, r) = (len(left), len(right));
    l != 0 && r != 0 && is_high_surrogate(left.point(l - 1)) && is_low_surrogate(right.point(0))
}

/// Whether concatenating this sequence joins a surrogate pair across a boundary.
#[inline(always)]
fn sequence_joins_surrogates(parts: impl Iterator<Item = Gc<Str>>) -> bool {
    let mut previous: Option<Gc<Str>> = None;
    for text in parts {
        if len(text) == 0 {
            continue;
        }
        if previous.is_some_and(|left| joins_surrogates(left, text)) {
            return true;
        }
        previous = Some(text);
    }
    false
}

/// Code points as UTF-16 decoding sees them. A stored astral point is already decoded,
/// but a Python string can also store the two halves next to each other.
fn decoded_points(text: Gc<Str>) -> impl Iterator<Item = u32> {
    decode_points(code_points(text))
}

fn decode_points(points: impl Iterator<Item = u32>) -> impl Iterator<Item = u32> {
    let mut points = points.peekable();
    std::iter::from_fn(move || {
        let high = points.next()?;
        if is_high_surrogate(high)
            && let Some(low) = points.next_if(|&cp| is_low_surrogate(cp))
        {
            return Some(combine_surrogates(high, low));
        }
        Some(high)
    })
}

const fn combine_surrogates(high: u32, low: u32) -> u32 {
    0x1_0000 + ((high - 0xD800) << 10) + (low - 0xDC00)
}

/// JavaScript repetition preserves UTF-16 units, combining adjacent surrogate halves.
/// The caller enforces its UTF-16 length limit before allocation.
pub fn repeat_utf16(rt: &mut Rt, text: Gc<Str>, count: usize) -> PyResult<Value> {
    if count > 1 && text.width() != 1 && len(text) > 1 {
        let points = decoded_points(text).count();
        let joins = joins_surrogates(text, text);
        if joins || points != len(text) {
            return repeat_decoded(rt, text, count, points, joins);
        }
    }
    repeat(rt, text, count)
}

/// The result has `count` periods, plus one extra point when UTF-16 boundaries join.
#[inline]
fn repeated_length(rt: &mut Rt, period: usize, count: usize, edge: usize) -> PyResult<usize> {
    period
        .checked_mul(count)
        .and_then(|n| n.checked_add(edge))
        .filter(|&n| isize::try_from(n).is_ok())
        .ok_or_else(|| rt.raise(Exc::OverflowError, "repeated string is too long"))
}

/// Repeat stored code points verbatim, preserving the source representation (including a
/// C-allocated string whose width is larger than its contents need).
fn repeat(rt: &mut Rt, text: Gc<Str>, count: usize) -> PyResult<Value> {
    let points = len(text);
    if count == 0 || points == 0 {
        return Ok(rt.shared.get().consts.empty_str);
    }
    if count == 1 {
        return exact(rt, text);
    }

    let length = repeated_length(rt, points, count, 0)?;
    let width = text.width();
    let result = unfilled_with_width(rt, length, width, is_ascii(text))?;
    if points == 1 {
        fill_point(result, 0, text.point(0), length);
        return Ok(result.value(rt));
    }
    let period = points * width;
    let total = length * width;
    // SAFETY: the fresh inline result has exactly the source width and `total` writable
    // bytes. The source may be a prefix; payload() points to its readable `period` bytes.
    unsafe {
        let source = text.payload();
        let output = result.tail().cast_mut();
        copy_bytes(source, output, period);
        repeat_prefix(output, period, total);
    }
    Ok(result.value(rt))
}

/// At least one surrogate pair must be decoded. This always requires four-byte units.
fn repeat_decoded(
    rt: &mut Rt,
    text: Gc<Str>,
    count: usize,
    points: usize,
    joins: bool,
) -> PyResult<Value> {
    // For L-mid-H with joining halves, the result is L (mid-HL) ... mid H:
    // one leading low, a periodic interior, and a final unpaired high.
    let edge = usize::from(joins);
    let period = points - edge;
    let length = repeated_length(rt, period, count, edge)?;
    let result = unfilled_with_width(rt, length, 4, false)?;
    for (index, cp) in decoded_points(text).take(period).enumerate() {
        write_point(result, index, cp);
    }
    if joins {
        let high = text.point(len(text) - 1);
        write_point(result, period, combine_surrogates(high, text.point(0)));
        write_point(result, length - 1, high);
    }
    // SAFETY: a full period starting at `edge` is initialized; exclude the final
    // unpaired high as well when boundaries join. The result is freshly allocated inline.
    unsafe {
        let output = result.tail().cast_mut().add(edge * 4);
        repeat_prefix(output, period * 4, (length - 2 * edge) * 4);
    }
    Ok(result.value(rt))
}

/// # Safety
/// `output` is writable for `total` bytes, with its first `filled` bytes initialized
/// and `0 < filled <= total`. Double this prefix until the result is full.
#[inline]
unsafe fn repeat_prefix(output: *mut u8, mut filled: usize, total: usize) {
    while filled < total {
        let size = filled.min(total - filled);
        // SAFETY: only the initialized prefix is read; the destination is disjoint.
        unsafe { copy_bytes(output, output.add(filled), size) };
        filled += size;
    }
}

/// The JavaScript string of the strs `parts` concatenated.
///
/// Their code points in order, with every high surrogate directly followed by a low
/// surrogate combined into one astral code point, as UTF-16 concatenation reads them.
/// Non-strs are skipped.
///
/// # Errors
/// Allocation failures.
pub fn concat_utf16_parts(rt: &mut Rt, parts: &[Value]) -> PyResult<Value> {
    concat_utf16_sequence(rt, parts.iter().filter_map(|&part| Gc::<Str>::downcast(part)))
}

/// [`concat_utf16_parts`] over a sequence of strs.
fn concat_utf16_sequence(rt: &mut Rt, parts: impl Iterator<Item = Gc<Str>>) -> PyResult<Value> {
    let mut points = Vec::new();
    for text in parts {
        for point in code_points(text) {
            if is_low_surrogate(point)
                && let Some(last) = points.last_mut()
                && is_high_surrogate(*last)
            {
                *last = 0x1_0000 + ((*last - 0xD800) << 10) + (point - 0xDC00);
            } else {
                points.push(point);
            }
        }
    }
    from_code_points(rt, &points)
}

/// The strs of `parts` with `separator` between each two, in joined order.
fn joined_sequence(separator: Gc<Str>, parts: &[Value]) -> impl Iterator<Item = Gc<Str>> {
    parts.iter().enumerate().flat_map(move |(index, &part)| {
        let separator = (index != 0).then_some(separator);
        separator.into_iter().chain(Gc::<Str>::downcast(part))
    })
}

/// Whether joining the strs `parts` with `separator` forms a surrogate pair across a
/// boundary.
fn join_pairs_surrogates(separator: Gc<Str>, parts: &[Value]) -> bool {
    sequence_joins_surrogates(joined_sequence(separator, parts))
}

/// JavaScript's `parts.join(separator)` of strs: [`join_parts`], except that surrogate pairs
/// split across a part and a separator (or two parts) combine as in [`concat_utf16`].
///
/// # Errors
/// As [`join_parts`].
pub fn join_utf16(rt: &mut Rt, separator: Gc<Str>, parts: &[Value]) -> PyResult<Value> {
    split::join_strs::<true, false>(rt, separator, parts)
        .unwrap_or_else(|index| Err(split::join_item_error(rt, index, parts[index])))
}

/// [`join_utf16`] of exact strs, or `None` with nothing done when a part is not one (its
/// `ToString` is the caller's): the check is the sizing pass, not one more pass.
pub fn try_join_utf16(rt: &mut Rt, separator: Gc<Str>, parts: &[Value]) -> Option<PyResult<Value>> {
    split::join_strs::<true, true>(rt, separator, parts).ok()
}

/// JavaScript's `left + right`: [`concat`], except that a lone high surrogate ending `left`
/// and a lone low surrogate starting `right` become one astral code point.
///
/// # Errors
/// As [`concat`].
#[inline]
pub fn concat_utf16(rt: &mut Rt, left: Gc<Str>, right: Gc<Str>) -> PyResult<Value> {
    let state = left.state.get() | right.state.get();
    if state & WIDE == 0 {
        return concat_narrow(rt, left, right);
    }
    concat_wide_utf16(rt, left, right)
}

#[inline(never)]
fn concat_wide_utf16(rt: &mut Rt, left: Gc<Str>, right: Gc<Str>) -> PyResult<Value> {
    if !joins_surrogates(left, right) {
        return concat_wide(rt, left, right);
    }
    let parts = [left.value(rt), right.value(rt)];
    concat_utf16_parts(rt, &parts)
}

/// JavaScript's `left + text.slice(start, end)` after integer conversion of the bounds,
/// without a temporary substring.
///
/// Both strings stay rooted across the allocation, even when an optimized copy only needs
/// their (possibly out-of-line) payloads afterwards.
pub fn append_utf16_substring(
    rt: &mut Rt, left: Gc<Str>, text: Gc<Str>, start: i64, end: i64,
) -> PyResult<Value> {
    let result = utf16::append_substring(rt, left, text, start, end);
    core::hint::black_box((left, text));
    result
}

/// Concatenate into a new exact string with known canonical width.
#[inline]
pub fn concat(rt: &mut Rt, left: Gc<Str>, right: Gc<Str>) -> PyResult<Value> {
    if (left.state.get() | right.state.get()) & WIDE == 0 {
        return concat_narrow(rt, left, right);
    }
    concat_wide(rt, left, right)
}

#[inline(always)]
fn concat_narrow(rt: &mut Rt, left: Gc<Str>, right: Gc<Str>) -> PyResult<Value> {
    let (a, b) = (len(left), len(right));
    if a == 0 {
        return exact(rt, right);
    }
    if b == 0 {
        return exact(rt, left);
    }
    let ls = left.state.get();
    let ascii = ls & right.state.get() & ASCII != 0;
    let length = joined_length(rt, a, b)?;
    if ls & Str::PREFIX_FLAG != 0 && b <= a
        && let Some(result) = accumulate::reuse_narrow(rt, left, right, length, ascii)
    {
        return result;
    }
    if appends_in_place(left, b) {
        return grow_narrow_concat(rt, left, right, length, ascii);
    }
    if right.state.get() & Str::PREFIX_FLAG != 0 && a < b
        && let Some(result) = accumulate::prepend(rt, left, right, length, if ascii { 127 } else { 255 })
    {
        return result;
    }
    if accumulate::gathers(length, 1) {
        return accumulate::gather(rt, length, if ascii { 127 } else { 255 }, |result| {
            copy_narrow_at(result, 0, left);
            copy_narrow_at(result, a, right);
        });
    }
    let result = unfilled_with_width(rt, length, 1, ascii)?;
    result.state.set(result.state.get() | CONCAT);
    copy_narrow_at(result, 0, left);
    copy_narrow_at(result, a, right);
    Ok(fresh_value(result))
}

#[cold]
#[inline(never)]
fn grow_narrow_concat(rt: &mut Rt, left: Gc<Str>, right: Gc<Str>, length: usize, ascii: bool) -> PyResult<Value> {
    accumulate::append(rt, left, length, if ascii { 127 } else { 255 },
        |result, at| copy_narrow_at(result, at, right))
}

#[inline(never)]
fn concat_wide(rt: &mut Rt, left: Gc<Str>, right: Gc<Str>) -> PyResult<Value> {
    if len(left) == 0 {
        return exact(rt, right);
    }
    if len(right) == 0 {
        return exact(rt, left);
    }
    if right.state.get() & Str::PREFIX_FLAG != 0 && len(left) < len(right) {
        let length = joined_length(rt, len(left), len(right))?;
        let maximum = maximum_for(left).max(maximum_for(right));
        if let Some(result) = accumulate::prepend(rt, left, right, length, maximum) {
            return result;
        }
    }
    concat_tail(rt, left, len(right), maximum_for(right), |result, at| copy_into(result, at, right))
}

/// Shortest part that makes a JS template [`template_in_place`].
const IN_PLACE_TEMPLATE_MIN: usize = 1024;

/// A JS template of `texts` with a long part (of at least [`IN_PLACE_TEMPLATE_MIN`] units):
/// - an accumulated string that the other parts can extend in its buffer (the latest
///   string of its buffer, with room in front for the parts before it): joined pairwise
///   ([`concat_utf16`]), so the long part is not copied;
/// - else, when the result is long enough ([`accumulate::gathers`]), one copy into a new
///   append buffer that later joins in front or after extend in place.
///
/// `None` (the caller copies every part into an exact string) otherwise.
///
/// # Errors
/// As [`concat_utf16`].
pub fn template_in_place(rt: &mut Rt, texts: &[Gc<Str>]) -> Option<PyResult<Value>> {
    let (index, &long) = texts.iter().enumerate().max_by_key(|&(_, &text)| len(text))?;
    if len(long) < IN_PLACE_TEMPLATE_MIN {
        return None;
    }
    let maximum = texts.iter().map(|&text| maximum_for(text)).max().unwrap_or(0);
    let before = texts[..index].iter().map(|&text| len(text)).sum();
    if long.state.get() & Str::PREFIX_FLAG != 0 && accumulate::extends_in_place(long, before, maximum) {
        return Some(join_around(rt, texts, index));
    }
    let length = texts.iter().try_fold(0_usize, |sum, &text| sum.checked_add(len(text)))?;
    if !accumulate::gathers(length, width_for(maximum)) {
        return None;
    }
    // A lone surrogate pair across a seam joins into one code point: the general join.
    let mut last: Option<Gc<Str>> = None;
    for &text in texts.iter().filter(|&&text| len(text) != 0) {
        if last.is_some_and(|last| joins_surrogates(last, text)) {
            return None;
        }
        last = Some(text);
    }
    Some(accumulate::gather(rt, length, maximum, |result| {
        let mut at = 0;
        for &text in texts {
            copy_into(result, at, text);
            at += len(text);
        }
    }))
}

/// `texts` joined as JavaScript `+` does, the parts before `texts[index]` first.
#[inline(never)]
fn join_around(rt: &mut Rt, texts: &[Gc<Str>], index: usize) -> PyResult<Value> {
    let joined = |value: Value| Gc::<Str>::exact(value).expect("a JS join is an exact str");
    let mut text = texts[index];
    if let [first, rest @ ..] = &texts[..index] {
        let mut head = *first;
        for &part in rest {
            head = joined(concat_utf16(rt, head, part)?);
        }
        text = joined(concat_utf16(rt, head, text)?);
    }
    for &part in &texts[index + 1..] {
        text = joined(concat_utf16(rt, text, part)?);
    }
    Ok(text.value(rt))
}

/// Largest width-1 join whose complete byte payload and terminator fit in five words.
pub const INLINE_JOIN_LIMIT: usize = 39;

/// Flag on inline join recipes whose low byte encodes capacity instead of length.
const INLINE_JOIN_VARIABLE: u16 = 0x200;

/// Whether an inline join recipe uses runtime length and ASCII metadata.
pub const fn inline_join_variable(spec: u16) -> bool {
    spec & INLINE_JOIN_VARIABLE != 0
}

/// Smallest supported string size class for a variable inline join of the observed length.
pub const fn inline_join_variable_spec(length: usize) -> Option<u16> {
    let capacity = match length {
        0..=7 => 7,
        8..=23 => 23,
        _ => return None,
    };
    Some(INLINE_JOIN_VARIABLE | capacity)
}

const _: () = {
    // All flat strings (even the empty singleton) own their first padded payload word.
    let Some(class) = gc::SizeClass::for_size(Str::DATA_OFFSET + 1) else {
        panic!("string header must fit a small class");
    };
    assert!(Str::DATA_OFFSET + 8 <= class.bytes());
};

/// Length and ASCII flag of an inline JIT join.
pub const fn inline_join_spec(length: usize, ascii: bool) -> Option<u16> {
    if length < 2 || length > INLINE_JOIN_LIMIT { return None; }
    Some(length as u16 | if ascii { 0x100 } else { 0 })
}

/// The size, initial metadata and padded payload length of an inline JIT join.
pub const fn inline_join_layout(spec: u16) -> Option<(usize, u64, u16)> {
    let n = (spec & 0xFF) as usize;
    let ascii = spec & 0x100 != 0;
    if inline_join_variable(spec) {
        if !matches!(n, 7 | 23) || spec != INLINE_JOIN_VARIABLE | n as u16 {
            return None;
        }
    } else if spec & !0x1FF != 0 || inline_join_spec(n, ascii).is_none() {
        return None;
    }
    let state = 1 | if ascii { ASCII as u64 } else { 0 };
    Some((Str::DATA_OFFSET + n + 1, state, (n + 1).div_ceil(8) as u16))
}

/// Allocate a private, zero-filled inline join for a refill or exit reconstruction.
/// Each payload word is replaced before publication.
pub fn alloc_inline_join(rt: &mut Rt, spec: u16) -> PyResult<Value> {
    let Some((size, _, words)) = inline_join_layout(spec) else {
        return Err(rt.raise(Exc::SystemError, "invalid inline string join"));
    };
    let length = usize::from(spec & 0xFF);
    let ty = rt.ty(BuiltinType::Str);
    // SAFETY: the exact type has no instance fields or release hook. Its metadata and
    // payload are fully initialized before any subsequent safepoint.
    let text = unsafe { rt.alloc_uninit_unreleased::<Str>(ty, size)? };
    init_inline_fields(text, length, 1, spec & 0x100 != 0);

    // SAFETY: size-class rounding covers the padded final word, including its terminator.
    unsafe { text.tail().cast_mut().write_bytes(0, usize::from(words) * 8) };
    Ok(fresh_value(text))
}

/// Copy a known width-1 string into freshly reserved width-1 storage.
#[inline(always)]
fn copy_narrow_at(target: Gc<Str>, at: usize, source: Gc<Str>) {
    debug_assert!(target.width() == 1 && source.width() == 1 && at + len(source) <= len(target));
    // SAFETY: the target is unpublished or written beyond the initialized backing
    // frontier. The source prefix always ends before the destination if they alias.
    unsafe { copy_bytes(source.payload(), target.payload().cast_mut().add(at), len(source)) };
}

/// Append `count` copies of a small piece if no surrogate pair joins across a seam.
///
/// Skipped intermediate strings must be dead and their allocations unobservable.
/// `None` means replay ordinary adds.
#[inline]
pub fn try_append_repeated_utf16(rt: &mut Rt, left: Gc<Str>, piece: Gc<Str>, count: usize) -> Option<PyResult<Value>> {
    let n = len(piece);
    if n > 32 || !(1..=128).contains(&count) || joins_surrogates(left, piece)
        || (count > 1 && joins_surrogates(piece, piece))
    {
        return None;
    }
    if n == 0 {
        return Some(exact(rt, left));
    }
    if count == 1 {
        return Some(concat(rt, left, piece));
    }
    if len(left) == 0 {
        return Some(repeat(rt, piece, count));
    }
    Some(concat_tail(rt, left, n * count, maximum_for(piece), |result, at| {
        copy_into(result, at, piece);
        let width = result.width();
        // SAFETY: the first period is initialized by copy_into; only the new,
        // disjoint suffix is extended to its reserved length.
        unsafe { repeat_prefix(result.payload().cast_mut().add(at * width), n * width, n * count * width) };
    }))
}

/// The concatenation of `N` nonempty width-1 strings, as an exact `str`.
///
/// One allocation for JS template literals. A width-1 string holds no surrogate, so this is
/// also the UTF-16 join. `None`, with nothing done, when a part is empty, wider than one byte
/// per code unit or an accumulation prefix: the general join handles it.
#[inline]
pub fn join_narrow<const N: usize>(rt: &mut Rt, texts: [Gc<Str>; N]) -> Option<PyResult<Value>> {
    narrow_join(rt, texts).map(|joined| joined.map(fresh_value))
}

/// [`join_narrow`] before the result is published, with no width dispatch per part.
#[inline(always)]
fn narrow_join<const N: usize>(rt: &mut Rt, texts: [Gc<Str>; N]) -> Option<PyResult<Gc<Str>>> {
    let mut length = 0_usize;
    let mut ascii = ASCII;
    for text in texts {
        let state = text.state.get();
        // An accumulation prefix takes the general join, which may append in place.
        if len(text) == 0 || state & WIDE != 0 || state & (Str::PREFIX_FLAG | SLICE) == Str::PREFIX_FLAG {
            return None;
        }
        length = length.checked_add(len(text)).filter(|&length| isize::try_from(length).is_ok())?;
        ascii &= state;
    }
    let result = match unfilled_with_width(rt, length, 1, ascii != 0) {
        Ok(result) => result,
        Err(error) => {
            cold_path();
            return Some(Err(error));
        }
    };
    let to = result.tail().cast_mut();
    let mut at = 0;
    for text in texts {
        // SAFETY: the fresh inline width-1 payload holds `length` units, the sum of these
        // width-1 parts' lengths; each lands after the previous ones.
        unsafe { copy_bytes(text.payload(), to.add(at), len(text)) };
        at += len(text);
    }
    Some(Ok(result))
}

/// JavaScript's `text + spelling`, or `spelling + text` when `spelling_first`.
///
/// A primitive's ASCII `ToString` spelling (a number's, `true`, `undefined`, …) is joined to
/// `text` in one allocation, without first making the spelling a string. ASCII never
/// completes a surrogate pair, so this is [`concat_utf16`] of the two. The JS `+` slow path
/// calls it (`"x=" + 0.5`).
///
/// # Errors
/// As [`concat`].
pub fn concat_ascii(rt: &mut Rt, text: Gc<Str>, spelling: &[u8], spelling_first: bool) -> PyResult<Value> {
    debug_assert!(spelling.is_ascii());
    if len(text) == 0 {
        // SAFETY: the spelling is ASCII.
        return unsafe { from_ascii_unchecked(rt, spelling) };
    }
    if spelling.is_empty() {
        return exact(rt, text);
    }
    concat_written(rt, text, spelling.len(), spelling_first, |result, at| write_ascii(result, at, spelling))
}

/// JavaScript's `text + value` of an integer, or `value + text` when `digits_first`.
///
/// The digits are counted, then written two per division straight into the joined string
/// (no intermediate string, scratch buffer or copy). The JS `+` slow path and the JIT's
/// `str + int` helper call it.
///
/// # Errors
/// As [`concat`].
pub fn concat_i64(rt: &mut Rt, text: Gc<Str>, value: i64, digits_first: bool) -> PyResult<Value> {
    if len(text) == 0 {
        return from_i64(rt, value);
    }
    let magnitude = value.unsigned_abs();
    let count = decimal_count(magnitude) + usize::from(value < 0);
    concat_written(rt, text, count, digits_first, |result, at| {
        if result.width() == 1 {
            // SAFETY: `count` fresh units at `at` in the unpublished width-1 result.
            unsafe { write_decimal(result.payload().cast_mut().add(at), count, magnitude, value < 0) };
        } else {
            let mut buffer = [0; 20];
            write_ascii(result, at, crate::int::decimal_ascii(value, &mut buffer));
        }
    })
}

/// `text` and `count` ASCII units that `write` fills at the offset it is given, joined in one
/// allocation: after `text` (appending to an accumulated concatenation in place, as
/// [`concat`] does) or, when `written_first`, before it. `text` is nonempty, `count` nonzero.
#[inline(always)]
fn concat_written(
    rt: &mut Rt, text: Gc<Str>, count: usize, written_first: bool, write: impl FnOnce(Gc<Str>, usize),
) -> PyResult<Value> {
    if !written_first && appends_in_place(text, count) {
        return concat_tail(rt, text, count, 127, write);
    }
    let length = joined_length(rt, len(text), count)?;
    let result = unfilled_allocation(rt, length, maximum_for(text))?;
    result.state.set(result.state.get() | CONCAT);
    if written_first {
        write(result, 0);
        copy_into(result, count, text);
    } else {
        copy_into(result, 0, text);
        write(result, len(text));
    }
    Ok(fresh_value(result))
}

/// The length of a concatenation of `left` and `right` code points, or `OverflowError`.
#[inline(always)]
fn joined_length(rt: &mut Rt, left: usize, right: usize) -> PyResult<usize> {
    left.checked_add(right)
        .filter(|&length| isize::try_from(length).is_ok())
        .ok_or_else(|| rt.raise(Exc::OverflowError, "strings are too large to concat"))
}

/// Whether appending `count` code points to `left` extends its accumulation buffer in
/// place ([`accumulate::append`]) rather than copying it into a new string: `left` is a
/// concatenation result of at least 64 code points, and the tail is no longer than it.
#[inline(always)]
fn appends_in_place(left: Gc<Str>, count: usize) -> bool {
    left.state.get() & CONCAT != 0 && len(left) >= 64 && count <= len(left)
}

/// The value of `text`, a string allocated just now as an exact `str` (so its tag is
/// known without comparing its type with the runtime's `str`).
#[inline(always)]
fn fresh_value(text: Gc<Str>) -> Value {
    Value::heap(abi::Kind::Str, text.as_ptr())
}

/// The number of decimal digits of `magnitude`: its bit length scaled by log10(2) (1233/4096)
/// is the count or one more than it, and one compare against a power of ten decides, where
/// `ilog10` takes a chain of compares and divisions.
#[inline(always)]
pub(crate) fn decimal_count(magnitude: u64) -> usize {
    const POWERS: [u64; 20] = {
        let mut table = [1_u64; 20];
        let mut at = 1;
        while at < table.len() {
            table[at] = table[at - 1] * 10;
            at += 1;
        }
        table
    };
    // Zero has the one digit of one; setting the low bit moves no value across a power of ten.
    let magnitude = magnitude | 1;
    let bits = magnitude.bit_width();
    let guess = (bits * 1233) >> 12;
    guess as usize + 1 - usize::from(magnitude < POWERS[guess as usize])
}

/// Writes `magnitude` in decimal, after a `-` when `negative`, as the `count` bytes at `dst`
/// (`count` is [`decimal_count`] plus the sign): two digits per division, from the end.
///
/// # Safety
/// `dst` is writable for `count` bytes, and `count` is exactly the spelling's length.
#[inline(always)]
pub(crate) const unsafe fn write_decimal(
    dst: *mut u8,
    count: usize,
    magnitude: u64,
    negative: bool,
) {
    let pairs = crate::int::DIGIT_PAIRS.as_ptr();
    let mut rest = magnitude;
    // SAFETY: the caller's contract: every write lands in `dst[..count]`, the digits from
    // the end and the sign at the start; a pair index is below 200.
    unsafe {
        let mut end = dst.add(count);
        while rest >= 100 {
            let pair = (rest % 100) as usize * 2;
            rest /= 100;
            end = end.sub(2);
            ptr::copy_nonoverlapping(pairs.add(pair), end, 2);
        }
        if rest >= 10 {
            ptr::copy_nonoverlapping(pairs.add(rest as usize * 2), end.sub(2), 2);
        } else {
            end.sub(1).write(b'0' + rest as u8);
        }
        if negative {
            dst.write(b'-');
        }
    }
}

/// Concatenate two nonempty pieces. The right piece need not exist as a string: its
/// writer fills only the new, disjoint tail, even if its source shares `left`'s backing.
#[inline]
fn concat_tail(
    rt: &mut Rt, left: Gc<Str>, count: usize, maximum: u32,
    fill: impl FnOnce(Gc<Str>, usize),
) -> PyResult<Value> {
    let length = joined_length(rt, len(left), count)?;
    let maximum = maximum_for(left).max(maximum);
    if appends_in_place(left, count) {
        return accumulate::append(rt, left, length, maximum, fill);
    }
    if accumulate::gathers(length, width_for(maximum)) {
        return accumulate::gather(rt, length, maximum, |result| {
            copy_into(result, 0, left);
            fill(result, len(left));
        });
    }
    let result = unfilled_allocation(rt, length, maximum)?;
    result.state.set(result.state.get() | CONCAT);
    copy_into(result, 0, left);
    fill(result, len(left));
    Ok(fresh_value(result))
}

/// Get a character or a slice, using the shared slice resolver.
pub fn getitem(rt: &mut Rt, text: Gc<Str>, key: Value) -> PyResult<Value> {
    if key.is_int() {
        return match list::small_index(key, len(text)) {
            Some(index) => item_at(rt, text, index).map(|value| value.expect("validated index")),
            None => Err(rt.raise(Exc::IndexError, "string index out of range")),
        };
    }
    if let Some(part) = Gc::<slicing::Slice>::downcast(key) {
        let (start, _, step, count) = slicing::resolve(rt, part, len(text))?;
        if step == 1 {
            return substring(rt, text, start as usize, start as usize + count);
        }
        let mut result = Builder::new();
        result.reserve(rt, count)?;
        let mut index = start;
        for n in 0..count {
            result.push(rt, text.point(index as usize))?;
            if n + 1 < count {
                index += step;
            }
        }
        return result.finish(rt);
    }
    if !key.is_int_or_bool()
        && !key.is_bigint()
        && rt.type_of(key).slot(crate::Slot::Index).is_none()
    {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "string indices must be integers, not '{}'",
                rt.type_name(key)
            ),
        ));
    }
    let index = number::index_isize(rt, key, Some(Exc::IndexError))?;
    let index = if index < 0 {
        index + len(text) as isize
    } else {
        index
    };
    if index < 0 || index as usize >= len(text) {
        return Err(rt.raise(Exc::IndexError, "string index out of range"));
    }
    item_at(rt, text, index as usize).map(|value| value.expect("validated index"))
}

/// Get one character, or return an exception-free miss past the end.
pub fn item_at(rt: &mut Rt, text: Gc<Str>, index: usize) -> PyResult<Option<Value>> {
    if index >= len(text) {
        return Ok(None);
    }
    let cp = text.point(index);
    from_known(rt, &[cp], cp).map(Some)
}

/// Test substring containment, rejecting non-string needles.
pub fn contains(rt: &mut Rt, text: Gc<Str>, item: Value) -> PyResult<bool> {
    let Some(needle) = Gc::<Str>::downcast(item) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "'in <string>' requires string as left operand, not {}",
                rt.type_name(item)
            ),
        ));
    };
    Ok(contains_str(text, needle))
}

/// `needle in text` for two strings: no Python, no allocation.
pub fn contains_str(text: Gc<Str>, needle: Gc<Str>) -> bool {
    search::find_range(text, needle, 0, len(text), search::Direction::Forward).is_some()
}

/// First occurrence of `needle` at or after the code-point offset `start`.
/// No allocation, coercion or callbacks.
pub fn find_str_from(text: Gc<Str>, needle: Gc<Str>, start: usize) -> Option<usize> {
    search::find_range(text, needle, start, len(text), search::Direction::Forward)
}

/// Count non-overlapping occurrences of `needle` in the exact string's code points.
pub fn literal_count(text: Gc<Str>, needle: Gc<Str>) -> usize {
    search::count_range(text, needle, 0, len(text))
}

/// Construct the appropriate ASCII or Unicode string iterator.
pub fn iter(rt: &mut Rt, text: Gc<Str>) -> PyResult<Value> {
    let ty = rt.ty(if is_ascii(text) {
        BuiltinType::StrAsciiIterator
    } else {
        BuiltinType::StrIterator
    });
    seqiter::new(rt, ty, text.value(rt))
}

fn escape_hex(builder: &mut Builder, rt: &mut Rt, cp: u32) -> PyResult<()> {
    let (marker, digits) = if cp <= 255 {
        (b'x', 2)
    } else if cp <= 65535 {
        (b'u', 4)
    } else {
        (b'U', 8)
    };
    builder.push(rt, 92)?;
    builder.push(rt, u32::from(marker))?;
    for index in (0..digits).rev() {
        builder.push(
            rt,
            u32::from(b"0123456789abcdef"[((cp >> (index * 4)) & 15) as usize]),
        )?;
    }
    Ok(())
}

/// Render Python's quote selection, escapes, and Unicode printability rules.
pub fn repr(rt: &mut Rt, text: Gc<Str>) -> PyResult<Value> {
    let single = code_points(text).any(|cp| cp == 39);
    let double = code_points(text).any(|cp| cp == 34);
    let quote = if single && !double { 34 } else { 39 };
    let mut result = Builder::new();
    result.reserve(rt, len(text).saturating_add(2))?;
    result.push(rt, quote)?;
    for cp in code_points(text) {
        match cp {
            9 | 10 | 13 => {
                result.push(rt, 92)?;
                result.push(
                    rt,
                    match cp {
                        9 => 116,
                        10 => 110,
                        _ => 114,
                    },
                )?;
            }
            92 => {
                result.push(rt, 92)?;
                result.push(rt, 92)?;
            }
            cp if cp == quote => {
                result.push(rt, 92)?;
                result.push(rt, cp)?;
            }
            cp if unicode::isprintable(cp) => result.push(rt, cp)?,
            cp => escape_hex(&mut result, rt, cp)?,
        }
    }
    result.push(rt, quote)?;
    result.finish(rt)
}

/// Escape the non-ASCII code points of already-rendered repr text.
pub fn ascii_escape(rt: &mut Rt, text: Gc<Str>) -> PyResult<Value> {
    if is_ascii(text) {
        return exact(rt, text);
    }
    let mut result = Builder::new();
    for cp in code_points(text) {
        if cp < 128 {
            result.push(rt, cp)?;
        } else {
            escape_hex(&mut result, rt, cp)?;
        }
    }
    result.finish(rt)
}

/// Format a string using the single formatting-package implementation.
pub fn format(rt: &mut Rt, text: Gc<Str>, spec: Gc<Str>) -> PyResult<Value> {
    formatting::format_str(rt, text, spec)
}

/// Register string storage, methods, empty string and the Latin-1 character cache.
pub fn init(rt: &mut Rt) -> PyResult<()> {
    rt.register_kind::<Str>();
    rt.set_builtin_layout(
        BuiltinType::Str,
        InstanceLayout {
            basic_size: size_of::<Str>() as u32,
            ..InstanceLayout::family(ObjKind::Str)
        },
    );
    rt.set_builtin_methods(BuiltinType::Str, methods::METHODS);
    rt.shared.get_mut().consts.empty_str = from_known(rt, &[], 0)?;
    for cp in 0..256 {
        rt.shared.get_mut().consts.latin1_chars[cp as usize] = from_known(rt, &[cp], cp)?;
    }
    let consts = &mut rt.shared.get_mut().consts;
    consts.small_int_strs[..10].copy_from_slice(&consts.latin1_chars[usize::from(b'0')..=usize::from(b'9')]);
    Ok(())
}

/// Non-moving, zero-terminated canonical units for C export. A prefix materializes a
/// private terminated copy on its first export; later appends cannot invalidate it.
pub fn data_ptr(rt: &mut Rt, text: Gc<Str>) -> PyResult<*mut u8> {
    if text.has_inline_units() {
        Ok(text.tail().cast_mut())
    } else {
        accumulate::terminated(rt, text)
    }
}

/// Writable units of a fresh, unpublished string from [`new_zeroed`] or
/// [`new_zeroed_with_type`]. The caller finishes writing before publishing it.
#[inline]
pub fn fresh_data_ptr(text: Gc<Str>) -> *mut u8 {
    assert!(text.has_inline_units());
    text.tail().cast_mut()
}

/// Canonical code-unit width of `text`: 1, 2 or 4.
pub fn unit_width(text: Gc<Str>) -> usize {
    text.width()
}

/// A fresh exact `str` of `length` zeroed code units sized for `maximum` (ASCII when
/// `maximum < 128`), unhashed and never a shared singleton; the caller writes the units
/// before publishing it.
#[inline]
pub fn new_zeroed(rt: &mut Rt, length: usize, maximum: u32) -> PyResult<Gc<Str>> {
    let ty = rt.ty(BuiltinType::Str);
    allocation(rt, ty, length, maximum)
}

/// A fresh `str` instance of `ty` (`str` or a subtype) of `length` zeroed code units sized
/// for `maximum`, unhashed, for C code (`tp_alloc` of a C subtype).
pub fn new_zeroed_with_type(
    rt: &mut Rt,
    ty: Gc<Type>,
    length: usize,
    maximum: u32,
) -> PyResult<Gc<Str>> {
    allocation(rt, ty, length, maximum)
}

#[cfg(test)]
mod tests {
    use super::{decimal_count, tail_word, write_decimal};

    #[test]
    fn decimal_digits_match_the_standard_formatter_at_every_power_of_ten() {
        let mut values = vec![0, 1, 9, i64::MAX, i64::MIN, i64::MIN + 1];
        let mut power = 1_i64;
        while let Some(next) = power.checked_mul(10) {
            values.extend([power - 1, power, power + 1, next - 1]);
            power = next;
        }
        for value in values.iter().flat_map(|&v| [v, v.wrapping_neg()]) {
            let expected = value.to_string();
            let magnitude = value.unsigned_abs();
            let count = decimal_count(magnitude) + usize::from(value < 0);
            assert_eq!(count, expected.len(), "{value}");
            let mut bytes = [0_u8; 20];
            // SAFETY: `count` is the spelling's length, at most 20 bytes.
            unsafe { write_decimal(bytes.as_mut_ptr(), count, magnitude, value < 0) };
            assert_eq!(&bytes[..count], expected.as_bytes(), "{value}");
        }
    }

    #[test]
    fn tail_word_matches_a_byte_loop_for_every_tail_length() {
        let bytes = [0x81_u8, 0x02, 0xF3, 0x04, 0x65, 0xA6, 0x07];
        for length in 0..=bytes.len() {
            let tail = &bytes[..length];
            let expected = tail.iter().enumerate().fold(0_u64, |word, (index, &byte)| {
                word | (u64::from(byte) << (index * 8))
            });
            assert_eq!(tail_word(tail), expected, "length {length}");
        }
    }
}
