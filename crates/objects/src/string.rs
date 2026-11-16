//! Immutable Python strings with canonical one-, two-, or four-byte inline storage.
//!
//! Payloads never move and include a zero terminator at their canonical unit width.
//! Code-point iterators are lossless, including lone surrogates; diagnostic `Display`
//! replaces surrogates with U+FFFD. Unicode semantics come from the pinned `unicode`
//! database. Hashes are cached lazily, and only explicit interning enters the runtime's
//! weak table. Builtin encoding and all native string methods live in the submodules.

use core::{cell::Cell, cmp::Ordering, fmt, ptr, slice};

use abi::{GcHeader, ObjKind, RootRange, Value};

use crate::{BuiltinType, ErrArg, Exc, Gc, HeapObject, InstanceLayout, PyResult, Rt, Type};
use crate::{format as formatting, number, seqiter, slice as slicing};

mod case;
mod codecs;
mod methods;
mod search;
mod split;

pub use codecs::{encode, encode_builtin};

const ASCII: u32 = 8;
const INTERNED: u32 = 16;

/// The immutable `str` family, with a trailing zero-terminated canonical-width payload.
#[repr(C)]
pub struct Str {
    header: GcHeader,
    hash: Cell<i64>,
    length: Cell<usize>,
    state: Cell<u32>,
}

// SAFETY: repr(C), header first, all-zero fields valid, no outgoing references;
// size includes the immutable inline payload and its zero terminator.
unsafe impl HeapObject for Str {
    const KIND: ObjKind = ObjKind::Str;

    fn size(&self) -> usize {
        size_of::<Self>() + (self.length.get() + 1) * self.width()
    }
}

impl Str {
    fn width(&self) -> usize {
        (self.state.get() & 7).max(1) as usize
    }

    const fn payload(&self) -> *const u8 {
        // SAFETY: every Str allocation includes its payload after this fixed prefix.
        unsafe { ptr::from_ref(self).cast::<u8>().add(size_of::<Self>()) }
    }

    fn point(&self, index: usize) -> u32 {
        debug_assert!(index < self.length.get());
        // SAFETY: index is in the initialized inline payload; its base is aligned to 8.
        unsafe {
            match self.width() {
                1 => u32::from(*self.payload().add(index)),
                2 => u32::from(*self.payload().cast::<u16>().add(index)),
                _ => *self.payload().cast::<u32>().add(index),
            }
        }
    }

    fn narrow(&self) -> Option<&[u8]> {
        if self.width() != 1 {
            return None;
        }
        // SAFETY: immutable, initialized inline storage; borrowed from the owner.
        Some(unsafe { slice::from_raw_parts(self.payload(), self.length.get()) })
    }
}

impl fmt::Display for Str {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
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

/// Return the code point at an in-bounds index.
pub fn code_point_at(text: Gc<Str>, index: usize) -> u32 {
    assert!(index < len(text), "string code point index out of bounds");
    text.point(index)
}

/// Return the number of code points.
pub fn len(text: Gc<Str>) -> usize {
    text.length.get()
}

/// Return whether every code point is ASCII.
pub fn is_ascii(text: Gc<Str>) -> bool {
    text.state.get() & ASCII != 0
}

/// Return whether the string is an entry in the runtime's weak intern table.
pub fn is_interned(text: Gc<Str>) -> bool {
    text.state.get() & INTERNED != 0
}

/// Return the number of entries currently held by the runtime's weak intern table.
pub fn interned_count(rt: &Rt) -> usize {
    rt.interned.count()
}

/// Allocate unpublished zero-filled string storage sized for `length` and `maximum`.
pub(crate) fn allocation(
    rt: &mut Rt,
    ty: Gc<Type>,
    length: usize,
    maximum: u32,
) -> PyResult<Gc<Str>> {
    let width = if maximum <= 255 {
        1
    } else if maximum <= 65535 {
        2
    } else {
        4
    };
    let size = length
        .checked_add(1)
        .and_then(|n| n.checked_mul(width))
        .and_then(|n| n.checked_add(size_of::<Str>()))
        .filter(|&size| isize::try_from(size).is_ok())
        .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    let text = rt.alloc::<Str>(ty, size)?;
    text.hash.set(-1);
    text.length.set(length);
    text.state
        .set(width as u32 | if maximum < 128 { ASCII } else { 0 });
    Ok(text)
}

fn write_point(text: Gc<Str>, index: usize, cp: u32) {
    debug_assert!(index < len(text));
    // SAFETY: called only while constructing fresh unpublished strings, within their
    // allocated payload. No shared reference to the trailing bytes exists yet.
    unsafe {
        let data = text.payload().cast_mut();
        match text.width() {
            1 => data.add(index).write(cp as u8),
            2 => data.cast::<u16>().add(index).write(cp as u16),
            _ => data.cast::<u32>().add(index).write(cp),
        }
    }
}

/// Copy immutable source storage into an unpublished, sufficiently wide target without allocating.
pub(crate) fn copy_into(target: Gc<Str>, start: usize, source: Gc<Str>) {
    debug_assert!(start + len(source) <= len(target));
    if target.width() == source.width() {
        // SAFETY: only called for fresh unpublished targets and distinct immutable
        // sources; the checked code-point range is within the target allocation.
        unsafe {
            ptr::copy_nonoverlapping(
                source.payload(),
                target.payload().cast_mut().add(start * target.width()),
                len(source) * source.width(),
            );
        };
    } else {
        for (offset, cp) in code_points(source).enumerate() {
            write_point(target, start + offset, cp);
        }
    }
}

fn from_known(rt: &mut Rt, points: &[u32], maximum: u32) -> PyResult<Value> {
    if points.is_empty() && !rt.consts.empty_str.is_unbound() {
        return Ok(rt.consts.empty_str);
    }
    if points.len() == 1 && maximum < 256 {
        let cached = rt.consts.latin1_chars[maximum as usize];
        if !cached.is_unbound() {
            return Ok(cached);
        }
    }
    let text = allocation(rt, rt.ty(BuiltinType::Str), points.len(), maximum)?;
    for (index, &cp) in points.iter().enumerate() {
        write_point(text, index, cp);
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

/// Construct an ASCII string by filling unpublished, initially zeroed code units in place.
///
/// The closure receives no runtime access and must fill only ASCII bytes; a non-ASCII
/// byte returns `SystemError` without publishing the string. Impossible lengths raise
/// `MemoryError`. Empty and single-character results reuse their shared singletons;
/// newly allocated strings are unhashed and uninterned, while reused singletons retain
/// their existing metadata. Validation uses the standard slice's word-at-a-time ASCII check.
pub fn from_ascii_fn(
    rt: &mut Rt,
    length: usize,
    fill: impl FnOnce(&mut [u8]),
) -> PyResult<Value> {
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
            let units = unsafe {
                slice::from_raw_parts_mut(result.payload().cast_mut(), length)
            };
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

/// Construct an exact string from UTF-8, using the narrowest canonical storage.
pub fn from_str(rt: &mut Rt, input: &str) -> PyResult<Value> {
    if input.is_empty() {
        return from_known(rt, &[], 0);
    }
    if input.len() == 1 {
        return from_known(
            rt,
            &[u32::from(input.as_bytes()[0])],
            u32::from(input.as_bytes()[0]),
        );
    }
    let ascii = input.is_ascii();
    let (length, maximum) = if ascii {
        (input.len(), 127)
    } else {
        input.chars().fold((0_usize, 0_u32), |(n, max), cp| {
            (n + 1, max.max(u32::from(cp)))
        })
    };
    if length == 1 && maximum < 256 {
        return from_known(rt, &[maximum], maximum);
    }
    let text = allocation(rt, rt.ty(BuiltinType::Str), length, maximum)?;
    if ascii {
        // SAFETY: new width-1 allocation with exactly input.len() initialized bytes.
        unsafe { ptr::copy_nonoverlapping(input.as_ptr(), text.payload().cast_mut(), input.len()) };
    } else {
        for (index, cp) in input.chars().enumerate() {
            write_point(text, index, u32::from(cp));
        }
    }
    Ok(text.value(rt))
}

fn receiver(value: Value) -> Gc<Str> {
    Gc::downcast(value).expect("str descriptor validated receiver")
}

/// Return an exact string, copying subclass storage without invoking Python.
pub(crate) fn exact(rt: &mut Rt, text: Gc<Str>) -> PyResult<Value> {
    if text.ty() == rt.ty(BuiltinType::Str) {
        return Ok(text.value(rt));
    }
    let copy = allocation(rt, rt.ty(BuiltinType::Str), len(text), maximum_for(text))?;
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

/// Return the narrowest substring at code-point offsets `start..end`.
///
/// Requires `start <= end <= len(text)` and panics otherwise. Empty ranges return
/// the canonical empty string; a nonempty full range reuses an exact builtin
/// string, while subclasses are copied into an exact `str`.
/// Uncached proper ranges copy directly into one allocation, without an intermediate buffer.
pub fn substring(rt: &mut Rt, text: Gc<Str>, start: usize, end: usize) -> PyResult<Value> {
    assert!(
        start <= end && end <= len(text),
        "substring range out of bounds"
    );
    if start == end {
        return Ok(rt.consts.empty_str);
    }
    if start == 0 && end == len(text) {
        return exact(rt, text);
    }
    if end - start == 1 {
        let cp = text.point(start);
        return from_known(rt, &[cp], cp);
    }
    let maximum = if is_ascii(text) {
        127
    } else {
        (start..end)
            .map(|index| text.point(index))
            .max()
            .unwrap_or(0)
    };
    let result = allocation(rt, rt.ty(BuiltinType::Str), end - start, maximum)?;
    if result.width() == text.width() {
        // SAFETY: both ranges are within immutable source/fresh target allocations.
        unsafe {
            ptr::copy_nonoverlapping(
                text.payload().add(start * text.width()),
                result.payload().cast_mut(),
                (end - start) * text.width(),
            );
        };
    } else {
        for index in start..end {
            write_point(result, index - start, text.point(index));
        }
    }
    Ok(result.value(rt))
}

struct ArgumentType {
    ty: crate::TypeName,
    none: bool,
}
impl fmt::Display for ArgumentType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.none {
            f.write_str("None")
        } else {
            self.ty.fmt(f)
        }
    }
}
fn argument_type(rt: &Rt, value: Value) -> ArgumentType {
    ArgumentType {
        ty: rt.type_name(value),
        none: value.is_none(),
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
        self.reserve(rt, 1)?;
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

fn rooted_values<T>(
    rt: &mut Rt,
    length: usize,
    body: impl FnOnce(&mut Rt, &mut [Value]) -> PyResult<T>,
) -> PyResult<T> {
    let mut values = Vec::new();
    values
        .try_reserve_exact(length)
        .map_err(|_| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    values.resize(length, Value::NONE);
    let mut roots = RootRange::new(values.as_ptr(), length);
    // SAFETY: root node and fixed-size backing array stay live until unlinked below.
    unsafe { rt.th.link_roots(&raw mut roots) };
    let result = body(rt, &mut values);
    // SAFETY: linked on this frame, including when body returns an exception.
    unsafe { rt.th.unlink_roots(&raw mut roots) };
    result
}

/// Return the cached hash, if hashing has already occurred.
pub fn cached_hash(text: Gc<Str>) -> Option<i64> {
    let hash = text.hash.get();
    (hash != -1).then_some(hash)
}

/// Compute and cache `SipHash-1-3` with the runtime's key, reserving -1.
pub fn hash(rt: &Rt, text: Gc<Str>) -> i64 {
    if let Some(value) = cached_hash(text) {
        return value;
    }
    // SAFETY: immutable inline payload contains len * width initialized bytes.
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
    let mut last = (data.len() as u64) << 56;
    for (index, &byte) in remainder.iter().enumerate() {
        last |= u64::from(byte) << (index * 8);
    }
    state[3] ^= last;
    sipround(&mut state);
    state[0] ^= last;
    state[2] ^= 255;
    for _ in 0..3 {
        sipround(&mut state);
    }
    state.into_iter().fold(0, |a, b| a ^ b)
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

/// Compare string contents without invoking Python.
pub fn eq(left: Gc<Str>, right: Gc<Str>) -> bool {
    if left == right {
        return true;
    }
    if len(left) != len(right) || left.width() != right.width() {
        return false;
    }
    if let (Some(a), Some(b)) = (left.narrow(), right.narrow()) {
        return a == b;
    }
    code_points(left).eq(code_points(right))
}

/// Compare strings in Unicode code-point order without invoking Python.
pub fn compare(left: Gc<Str>, right: Gc<Str>) -> Ordering {
    if let (Some(a), Some(b)) = (left.narrow(), right.narrow()) {
        return a.cmp(b);
    }
    code_points(left).cmp(code_points(right))
}

/// Concatenate into a new exact string with known canonical width.
pub fn concat(rt: &mut Rt, left: Gc<Str>, right: Gc<Str>) -> PyResult<Value> {
    if len(left) == 0 {
        return exact(rt, right);
    }
    if len(right) == 0 {
        return exact(rt, left);
    }
    let length = len(left)
        .checked_add(len(right))
        .filter(|&length| isize::try_from(length).is_ok())
        .ok_or_else(|| rt.raise(Exc::OverflowError, "strings are too large to concat"))?;
    let result = allocation(
        rt,
        rt.ty(BuiltinType::Str),
        length,
        maximum_for(left).max(maximum_for(right)),
    )?;
    copy_into(result, 0, left);
    copy_into(result, len(left), right);
    Ok(result.value(rt))
}

/// Get a character or a slice, using the shared slice resolver.
pub fn getitem(rt: &mut Rt, text: Gc<Str>, key: Value) -> PyResult<Value> {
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
    Ok(search::find_range(text, needle, 0, len(text), search::Direction::Forward).is_some())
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
    rt.consts.empty_str = from_known(rt, &[], 0)?;
    for cp in 0..256 {
        rt.consts.latin1_chars[cp as usize] = from_known(rt, &[cp], cp)?;
    }
    Ok(())
}
