//! `UTF-16` offsets into four-byte strings (`JavaScript`'s `length`, `charCodeAt`,
//! `codePointAt` and `s[i]`).
//!
//! One- and two-byte strings hold only BMP code points, so their `UTF-16` offsets are their
//! code-point indices. A four-byte string may hold astral code points, each two `UTF-16`
//! units, so it carries a [`Utf16Index`] after its units (or its append-buffer prefix): its
//! astral count and first astral position, computed together on a length query, and a seek
//! cursor. Before the first astral and throughout a string with only one astral, offsets
//! translate arithmetically. Other lookups scan from the cursor or start, whichever is nearer.
//! Walking forwards or backwards costs O(1) per step; random access is O(n) in the worst case.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};

use xutf::{Utf16, Utf32, unit_offset};

use crate::Gc;
use super::Str;

/// The `UTF-16` lookup cache of a four-byte string. All zeros (a fresh allocation) is empty.
/// Every field is only a cache; atomics so that a reader on another thread sees a whole
/// cursor.
#[repr(C)]
pub(super) struct Utf16Index {
    /// Low half: one more than the astral count ([`COUNT`] bits), or zero if not counted,
    /// and [`CLEAN`] if no surrogate half is stored. High half: the first astral position
    /// (saturated). Read all facts in one relaxed load.
    astral: AtomicU64,
    /// The code point the last lookup found (low half) and the astral code points before it
    /// (high half).
    cursor: AtomicU64,
}

impl Utf16Index {
    /// No count yet and the cursor at the start.
    pub(super) const fn new() -> Self {
        Self {
            astral: AtomicU64::new(0),
            cursor: AtomicU64::new(0),
        }
    }
}

/// Half-open range for ECMAScript `slice` after integer conversion. Absent bounds
/// are passed as zero and `i64::MAX`; a reversed interval is empty, not swapped.
fn slice_bounds(size: usize, start: i64, end: i64) -> (usize, usize) {
    let clamp = |bound: i64| {
        let magnitude = usize::try_from(bound.unsigned_abs()).unwrap_or(usize::MAX);
        if bound < 0 { size.saturating_sub(magnitude) } else { magnitude.min(size) }
    };
    let lo = clamp(start);
    (lo, clamp(end).max(lo))
}

/// The astral count (plus one) bits of the low half of [`Utf16Index::astral`].
const COUNT: u32 = !CLEAN;
/// Set in [`Utf16Index::astral`] when the string stores no surrogate half: no
/// substring of it has adjacent halves that its UTF-16 decoding would combine.
const CLEAN: u32 = 1 << 31;

/// Each stored code point contributes one UTF-16 unit, plus one if it is outside the BMP.
#[inline]
fn count_astral(units: &[u32]) -> usize {
    units.iter().map(|&cp| usize::from(cp > 0xFFFF)).sum()
}

/// Whether `units` store a surrogate half. One branch-free pass the compiler vectorizes.
#[inline]
fn has_halves(units: &[u32]) -> bool {
    units.iter().fold(false, |any, &cp| any | (cp.wrapping_sub(0xD800) < 0x800))
}

/// The first astral code point of `units`, testing 16 at a time.
#[inline]
fn first_astral(units: &[u32]) -> Option<usize> {
    let (chunks, tail) = units.as_chunks::<16>();
    let wide = |cp: &u32| *cp > 0xFFFF;
    for (i, chunk) in chunks.iter().enumerate() {
        if chunk.iter().fold(false, |any, &cp| any | (cp > 0xFFFF)) {
            return chunk.iter().position(wide).map(|at| i * 16 + at);
        }
    }
    tail.iter().position(wide).map(|at| chunks.len() * 16 + at)
}

/// The astral code points of `units`, counted once into `index`.
pub(super) fn astral_count(units: &[u32], index: &Utf16Index, back: &AtomicU32) -> usize {
    let known = index.astral.load(Relaxed) as u32 & COUNT;
    if known != 0 {
        return known as usize - 1;
    }
    let first = first_astral(units);
    let (count, halves) = match first {
        Some(at) => {
            let rest = &units[at + 1..];
            (1 + count_astral(rest), has_halves(&units[..at]) || has_halves(rest))
        }
        None => (0, has_halves(units)),
    };
    record(units, index, back, count, first.unwrap_or(0), !halves);
    count
}

/// Store the astral facts of `units`: `count`, the `first` astral position and whether the
/// text is `clean` of surrogate halves. A unique astral's distance from the end goes into
/// `back` too.
fn record(units: &[u32], index: &Utf16Index, back: &AtomicU32, count: usize, first: usize, clean: bool) {
    if count <= 1 {
        let distance = if count == 0 { 0 } else { units.len() - first };
        if let Ok(distance) = u32::try_from(distance) {
            back.store(distance, Relaxed);
        }
    }
    if let Ok(stored) = u32::try_from(count + 1)
        && stored & CLEAN == 0
    {
        let position = u32::try_from(first).unwrap_or(u32::MAX);
        let flag = if clean { CLEAN } else { 0 };
        index.astral.store(u64::from(position) << 32 | u64::from(stored | flag), Relaxed);
    }
}

/// Whether a counted four-byte string is known to store no surrogate half.
pub(super) fn is_clean(text: Gc<Str>) -> bool {
    text.utf16().is_some_and(|(_, index)| index.astral.load(Relaxed) as u32 & CLEAN != 0)
}

/// The code point holding the `UTF-16` offset `offset` of `units`, and whether `offset` is
/// the low half of its surrogate pair; `None` past the end.
#[inline]
pub(super) fn locate(units: &[u32], index: &Utf16Index, offset: usize) -> Option<(usize, bool)> {
    let known = index.astral.load(Relaxed);
    let count_plus_one = known as u32 & COUNT;
    if count_plus_one != 0 {
        if count_plus_one == 1 {
            return (offset < units.len()).then_some((offset, false));
        }
        let first = (known >> 32) as usize;
        if offset <= first {
            // Includes the first astral's high surrogate (or just BMP if saturated).
            return Some((offset, false));
        }
        if count_plus_one == 2 && first != u32::MAX as usize {
            let at = offset - 1;
            return (at < units.len()).then_some((at, at == first));
        }
    }
    seek(units, index, offset)
}

/// Keep the cursor walk out of callers whose positions translate directly.
fn seek(units: &[u32], index: &Utf16Index, offset: usize) -> Option<(usize, bool)> {
    // The cursor packs two 32-bit halves; a longer string scans from the start.
    let cursor_fits = u32::try_from(units.len()).is_ok();
    let (mut at, mut before) = if cursor_fits {
        let cursor = index.cursor.load(Relaxed);
        ((cursor & 0xFFFF_FFFF) as usize, (cursor >> 32) as usize)
    } else {
        (0, 0)
    };
    // Behind the cursor, start over when the start is nearer.
    let here = at + before;
    if offset < here && offset <= here - offset {
        (at, before) = (0, 0);
    }
    let here = at + before;
    if offset == here {
        return (at < units.len()).then_some((at, false));
    } else if offset.checked_sub(here) == Some(1) {
        if *units.get(at)? > 0xffff {
            return Some((at, true));
        }
        at += 1;
        if at == units.len() {
            return None;
        }
    } else if offset > here {
        // The code point holding `offset`, and the astral code points passed to reach it.
        let found = at + unit_offset::<Utf32, Utf16>(&units[at..], offset - here);
        if found == units.len() {
            return None;
        }
        before += count_astral(&units[at..found]);
        at = found;
    } else {
        loop {
            at -= 1;
            before -= usize::from(units[at] > 0xFFFF);
            if at + before <= offset {
                break;
            }
        }
    }
    if cursor_fits {
        index
            .cursor
            .store(((before as u64) << 32) | at as u64, Relaxed);
    }
    Some((at, offset > at + before))
}

/// A position *between* UTF-16 units. `low` means the boundary falls between
/// the halves of the astral code point at `at`. Only positioning uses the shared
/// lookup cache; stepping and copying a candidate cursor have no side effects.
#[derive(Clone, Copy)]
struct Cursor {
    text: Gc<Str>,
    at: usize,
    low: bool,
}

impl Cursor {
    fn at(text: Gc<Str>, offset: usize) -> Self {
        let (at, low) = if offset == 0 { (0, false) }
        else if let Some((units, cache)) = text.utf16() {
            locate(units, cache, offset).unwrap_or((units.len(), false))
        } else { (offset.min(super::len(text)), false) };
        Self { text, at, low }
    }

    fn step<const BACK: bool>(&mut self) -> Option<u16> {
        if BACK {
            if !self.low {
                self.at = self.at.checked_sub(1)?;
                let cp = self.text.point(self.at);
                if cp <= 0xffff { return Some(cp as u16); }
                self.low = true;
                return Some((0xdc00 | ((cp - 0x10000) & 1023)) as u16);
            }
            self.low = false;
            return Some((0xd800 | ((self.text.point(self.at) - 0x10000) >> 10)) as u16);
        }
        if self.at == super::len(self.text) { return None; }
        let cp = self.text.point(self.at);
        if cp > 0xffff && !self.low {
            self.low = true;
            return Some((0xd800 | ((cp - 0x10000) >> 10)) as u16);
        }
        self.at += 1;
        self.low = false;
        Some(if cp <= 0xffff { cp as u16 } else { (0xdc00 | ((cp - 0x10000) & 1023)) as u16 })
    }

    fn matches<const BACK: bool>(mut self, mut pattern: Self) -> bool {
        while let Some(unit) = pattern.step::<BACK>() {
            if self.step::<BACK>() != Some(unit) { return false; }
        }
        true
    }
}

/// ECMAScript `slice` after integer conversion. `i64::MAX` as the end selects
/// the rest of the string. No need to query the four-byte length a second time
/// when positioning the cut.
pub fn slice(rt: &mut crate::Rt, text: Gc<Str>, start: i64, end: i64) -> crate::PyResult<abi::Value> {
    let size = super::utf16_len(text);
    let (lo, hi) = slice_bounds(size, start, end);
    substring_at(rt, text, lo, hi, size)
}

/// Slice by UTF-16 offsets, including either half of a surrogate pair. A four-byte
/// partial range decodes only the requested units, never the rest of the subject.
pub fn substring(rt: &mut crate::Rt, text: Gc<Str>, start: usize, end: usize) -> crate::PyResult<abi::Value> {
    let size = super::utf16_len(text);
    assert!(start <= end && end <= size);
    substring_at(rt, text, start, end, size)
}

fn substring_at(
    rt: &mut crate::Rt, text: Gc<Str>, start: usize, end: usize, size: usize,
) -> crate::PyResult<abi::Value> {
    if text.width() <= 2 {
        return super::substring(rt, text, start, end);
    }
    if start == 0 && end == size { return super::exact(rt, text); }
    if start == end { return super::substring(rt, text, 0, 0); }
    let lo = Cursor::at(text, start);
    if !lo.low {
        // A suffix needs no seek to the end: its end boundary is the last point.
        let hi = if end == size { Cursor { text, at: super::len(text), low: false } } else { Cursor::at(text, end) };
        if !hi.low {
            let points = &text.ucs4().expect("four-byte string")[lo.at..hi.at];
            // A point-aligned offset exceeds its point index by the astrals before it.
            let astrals = (end - hi.at) - (start - lo.at);
            let result = if astrals != 0 && (is_clean(text) || !has_halves(points)) {
                // No stored surrogate halves to pair up: the points are the result's,
                // and the boundaries already counted its astrals.
                Some(wide_copy(rt, text, lo.at, points, astrals))
            } else {
                wide_run_max(points).map(|maximum| super::from_known(rt, points, maximum))
            };
            if let Some(result) = result {
                core::hint::black_box(text);
                return result;
            }
        }
    }
    from_units(rt, || lo.units(end - start))
}

/// A four-byte string of `points`, the code points of `text` from `at`, which hold
/// `astrals` astral code points and no surrogate halves: a shared slice when long enough
/// ([`super::shares`]), else a copy. Its [`Utf16Index`] starts counted and clean: `length`,
/// offset lookups and slices of it need no scan of their own.
fn wide_copy(
    rt: &mut crate::Rt, text: Gc<Str>, at: usize, points: &[u32], astrals: usize,
) -> crate::PyResult<abi::Value> {
    // The first astral of `text` at or after `at` is the copy's first one.
    let known = text.utf16().map_or(0, |(_, index)| index.astral.load(Relaxed));
    let source_first = (known >> 32) as usize;
    let first = if known as u32 & COUNT != 0 && source_first != u32::MAX as usize && at <= source_first {
        source_first - at
    } else {
        first_astral(points).expect("an astral point")
    };
    let copy = if super::shares(text, points.len()) {
        super::accumulate::share(rt, text, at, points.len(), false)?
    } else {
        let copy = super::unfilled_allocation(rt, points.len(), 0x10_FFFF)?;
        // SAFETY: the fresh, unpublished four-byte payload holds `points.len()` units and
        // shares no memory with `points`.
        unsafe { core::ptr::copy_nonoverlapping(points.as_ptr(), copy.payload().cast_mut().cast::<u32>(), points.len()) };
        copy
    };
    let (units, index) = copy.utf16().expect("a four-byte copy");
    record(units, index, &copy.utf16_back, astrals, first, true);
    Ok(super::fresh_value(copy))
}


/// The code point of a four-byte string holding `UTF-16` offset `offset`, and the offset at
/// which that point starts (one less when `offset` is a low surrogate half). Found through
/// the string's shared lookup cursor, so successive nearby offsets cost O(1) each. `None`
/// for a narrower string or an offset at or past the end.
pub fn point_at(text: &Gc<Str>, offset: usize) -> Option<(usize, usize)> {
    let (units, index) = text.utf16()?;
    let (at, low) = locate(units, index, offset)?;
    Some((at, offset - usize::from(low)))
}

/// A four-byte string's code points, `UTF-16` length and first astral point (whose index
/// is also its `UTF-16` offset; the point count without one). `None` for a narrower string,
/// whose code points are its `UTF-16` units.
pub fn layout(text: &Gc<Str>) -> Option<(&[u32], usize, usize)> {
    let (units, index) = text.utf16()?;
    let count = astral_count(units, index, &text.utf16_back);
    let known = index.astral.load(Relaxed);
    let first = if count == 0 {
        units.len()
    } else if known as u32 & COUNT != 0 && (known >> 32) < u64::from(u32::MAX) {
        (known >> 32) as usize
    } else {
        first_astral(units).expect("an astral point")
    };
    Some((units, units.len() + count, first))
}

/// Append the `UTF-16` code units of `text`. Runs of BMP code points copy in bulk; only
/// astral code points split.
pub fn extend_units(out: &mut Vec<u16>, text: Gc<Str>) {
    if let Some(bytes) = text.narrow() {
        out.extend(bytes.iter().map(|&b| u16::from(b)));
        return;
    }
    if let Some(units) = text.ucs2() {
        out.extend_from_slice(units);
        return;
    }
    let (points, size, first) = layout(&text).expect("a four-byte string");
    out.reserve(size);
    let mut rest = points;
    let mut bmp = first;
    loop {
        out.extend(rest[..bmp].iter().map(|&cp| cp as u16));
        let Some(&cp) = rest.get(bmp) else { break };
        let v = cp - 0x1_0000;
        out.extend([(0xD800 | (v >> 10)) as u16, (0xDC00 | (v & 0x3FF)) as u16]);
        rest = &rest[bmp + 1..];
        bmp = rest.iter().position(|&cp| cp > 0xFFFF).unwrap_or(rest.len());
    }
}

/// `UTF-16` code-unit order (`JavaScript`'s `<` on strings), reading only up to the first
/// difference: identical code points have identical units.
pub fn compare(x: Gc<Str>, y: Gc<Str>) -> core::cmp::Ordering {
    let shorter = super::len(x).min(super::len(y));
    let same = match (x.ucs4(), y.ucs4()) {
        (Some(a), Some(b)) => a.iter().zip(b).position(|(a, b)| a != b).unwrap_or(shorter),
        _ => (0..shorter).find(|&i| x.point(i) != y.point(i)).unwrap_or(shorter),
    };
    let mut a = Cursor { text: x, at: same, low: false };
    let mut b = Cursor { text: y, at: same, low: false };
    core::iter::from_fn(|| a.step::<false>()).cmp(core::iter::from_fn(|| b.step::<false>()))
}

/// A proper, point-aligned UCS-4 substring can be copied directly unless its UTF-16
/// decoding combines adjacent surrogate halves supplied by Python interop.
fn wide_run_max(points: &[u32]) -> Option<u32> {
    let maximum = *points.iter().max()?;
    (maximum < 0xd800 || !points.windows(2).any(|p|
        super::is_high_surrogate(p[0]) && super::is_low_surrogate(p[1])))
        .then_some(maximum)
}

/// `left + text.slice(start, end)` on primitive strings and signed integer bounds.
/// Copy just the selected run into the final storage; a wide source does not force
/// the result to be wide. The growing-left case uses the ordinary append buffer.
pub(super) fn append_substring(
    rt: &mut crate::Rt, left: Gc<Str>, text: Gc<Str>, start: i64, end: i64,
) -> crate::PyResult<abi::Value> {
    let size = super::utf16_len(text);
    let (start, end) = slice_bounds(size, start, end);
    if start == end { return super::exact(rt, left); }
    if super::len(left) == 0 {
        return if text.width() <= 2 { super::substring(rt, text, start, end) }
            else { substring(rt, text, start, end) };
    }
    let lo = Cursor::at(text, start);
    let full = start == 0 && end == size;
    let hi = if end == size { Cursor { text, at: super::len(text), low: false } }
        else { Cursor::at(text, end) };

    // concat_utf16 decodes both entire operands only if their boundary joins. This
    // distinction matters for interop strings containing two *stored* surrogate halves.
    if left.width() != 1 && text.width() != 1
        && super::is_high_surrogate(left.point(super::len(left) - 1))
        && (lo.low || super::is_low_surrogate(text.point(lo.at)))
    {
        let prefix = Cursor::at(left, 0);
        let prefix_units = super::utf16_len(left);
        return from_units(rt, || prefix.units(prefix_units).chain(lo.units(end - start)));
    }
    if full { return super::concat(rt, left, text); }

    let left_max = super::maximum_for(left);
    let (a, b) = (lo.at, hi.at);
    let maximum = if let Some(bytes) = text.narrow() {
        if left_max >= 255 || super::is_ascii(text) || bytes[a..b].is_ascii() { 127 } else { 255 }
    } else if let Some(units) = text.ucs2() {
        if left_max >= 65535 { 65535 }
        else { u32::from(*units[a..b].iter().max().expect("nonempty BMP slice")) }
    } else {
        let points = &text.ucs4().expect("wide string")[a..b];
        let direct = if lo.low || hi.low { None } else { wide_run_max(points) };
        let Some(maximum) = direct else {
            // A proper four-byte slice decodes split endpoints and adjacent Python
            // surrogate halves. The left operand stays byte-for-byte unchanged.
            let points = || decoded(lo.units(end - start));
            let (count, maximum) = points().fold((0, 0), |(n, m), cp| (n + 1, m.max(cp)));
            return super::concat_tail(rt, left, count, maximum, |result, at| {
                for (i, cp) in points().enumerate() { super::write_point(result, at + i, cp); }
            });
        };
        maximum
    };
    super::concat_tail(rt, left, b - a, maximum, |result, at| {
        super::copy_range(result, at, text, a, b);
    })
}

impl Cursor {
    fn units(mut self, count: usize) -> impl Iterator<Item = u16> {
        (0..count).map(move |_| self.step::<false>().expect("slice in bounds"))
    }
}

/// All UTF-16 units in order, preserving isolated surrogates.
pub(super) fn units(text: Gc<Str>) -> impl Iterator<Item = u16> {
    let mut cursor = Cursor::at(text, 0);
    core::iter::from_fn(move || cursor.step::<false>())
}

fn decoded(units: impl Iterator<Item = u16>) -> impl Iterator<Item = u32> {
    char::decode_utf16(units).map(|result| match result {
        Ok(ch) => u32::from(ch),
        Err(lone) => u32::from(lone.unpaired_surrogate()),
    })
}

/// Decode a repeatable sequence with no intermediate code-point buffer. Lone
/// surrogate units are valid, including at either cut of a substring.
pub fn from_units<I: Iterator<Item = u16>>(
    rt: &mut crate::Rt, units: impl Fn() -> I,
) -> crate::PyResult<abi::Value> {
    let points = || decoded(units());
    let (count, maximum) = points().fold((0, 0), |(n, m), cp| (n + 1, m.max(cp)));
    super::from_sized_code_points(rt, count, maximum, points())
}

/// `startsWith` at `pos`, or `endsWith` at `pos` (the exclusive end).
/// Positions beyond the end are clamped as in ECMAScript.
#[inline]
pub fn affix(text: Gc<Str>, pattern: Gc<Str>, pos: usize, suffix: bool) -> bool {
    if text.width() <= 2 && pattern.width() <= 2 {
        let n = super::len(pattern);
        let pos = pos.min(super::len(text));
        let Some(start) = (if suffix { pos.checked_sub(n) } else { Some(pos) }) else { return false };
        return n <= super::len(text) - start && super::slice_eq(text, start, start + n, pattern);
    }
    let hay = Cursor::at(text, pos);
    // Identical code points imply identical UTF-16 units. An unsuccessful
    // raw comparison need not disprove a match (for instance adjacent Python
    // surrogates against one scalar), except with a Latin-1 needle.
    let n = super::len(pattern);
    if n == 0 { return true; }
    if !hay.low {
        let start = if suffix { hay.at.checked_sub(n) } else { Some(hay.at) };
        if let Some(start) = start
            && n <= super::len(text) - start
            && super::slice_eq(text, start, start + n, pattern)
        {
            return true;
        }
    }
    if pattern.width() == 1 { return false; }
    if suffix {
        hay.matches::<true>(Cursor { text: pattern, at: super::len(pattern), low: false })
    } else {
        hay.matches::<false>(Cursor::at(pattern, 0))
    }
}

/// First occurrence starting at or after `pos`, or last occurrence starting at or
/// before it.
///
/// One-/two-byte texts already have UTF-16 offsets. A four-byte string must match even
/// half an astral character, without allocating a transcoded copy.
#[inline]
pub fn find<const BACK: bool>(
    text: Gc<Str>, pattern: Gc<Str>, pos: usize,
) -> Option<usize> {
    if !BACK && let Some(bytes @ [_, ..]) = pattern.narrow() {
        return find_latin1::<true>(text, pattern, bytes, pos);
    }
    if !BACK && text.width() <= 2 {
        let len = super::len(text);
        let start = pos.min(len);
        // The text's code points are UTF-16 units. Even for an astral needle,
        // its code point count is a lower bound: no need to look up either payload.
        if super::len(pattern) > len - start {
            return None;
        }
    }
    find_units::<BACK>(text, pattern, pos)
}

/// Whether a UTF-16 match starts at or after `pos`. For a Latin-1 pattern the
/// raw hit is conclusive: unlike `indexOf`, no hit offset needs translating.
pub fn contains(text: Gc<Str>, pattern: Gc<Str>, pos: usize) -> bool {
    if let Some(bytes) = pattern.narrow() {
        return bytes.is_empty() || find_latin1::<false>(text, pattern, bytes, pos).is_some();
    }
    find_units::<false>(text, pattern, pos).is_some()
}

/// Search a nonempty Latin-1 pattern in the stored units. Such a pattern can
/// never start inside, or consume part of, a surrogate pair. Only index-returning
/// callers need a UTF-16 offset; even those need no full-string length query.
#[inline]
fn find_latin1<const OFFSET: bool>(
    text: Gc<Str>, pattern: Gc<Str>, bytes: &[u8], pos: usize,
) -> Option<usize> {
    if let Some(hay) = text.narrow() {
        return super::search::find_bytes(hay.get(pos..)?, bytes).map(|hit| pos + hit);
    }
    if let Some(hay) = text.ucs2() {
        if let [unit] = bytes {
            return wide_unit(hay.get(pos..)?, u16::from(*unit)).map(|at| pos + at);
        }
        return super::search::find_range(text, pattern, pos, hay.len(), super::search::Direction::Forward);
    }
    let (points, index) = text.utf16()?;
    let (at, low) = if pos == 0 { (0, false) } else { locate(points, index, pos)? };
    let start = at + usize::from(low);
    let hit = if let [unit] = bytes {
        start + wide_unit(&points[start..], u32::from(*unit))?
    } else {
        super::search::find_range(text, pattern, start, points.len(), super::search::Direction::Forward)?
    };
    if !OFFSET { return Some(hit); }
    let known = index.astral.load(Relaxed);
    let first = (known >> 32) as usize;
    let count_plus_one = known as u32 & COUNT;
    // The first astral position can be saturated for a very large string. In
    // that case it still proves the prefix, but cannot locate the low half.
    if count_plus_one != 0 && (count_plus_one == 1 || hit <= first) {
        return Some(hit);
    }
    if count_plus_one == 2 && first != u32::MAX as usize {
        return Some(hit + 1);
    }
    Some(pos - usize::from(low) + (hit - at) + count_astral(&points[at..hit]))
}

/// A one-unit pattern needs neither widening a pattern buffer nor constructing
/// a substring finder. `contains` checks whole chunks; only the matching chunk
/// and the short tail need an exact position.
#[inline]
fn wide_unit<T: PartialEq>(hay: &[T], unit: T) -> Option<usize> {
    let (chunks, tail) = hay.as_chunks::<16>();
    let (base, rest) = if let Some(i) = chunks.iter().position(|chunk| chunk.contains(&unit)) {
        (i * 16, chunks[i].as_slice())
    } else {
        (chunks.len() * 16, tail)
    };
    rest.iter().position(|x| *x == unit).map(|i| base + i)
}

// Keep the transcoding cursor loop out of the inline narrow dispatch.
fn find_units<const BACK: bool>(text: Gc<Str>, pattern: Gc<Str>, pos: usize) -> Option<usize> {
    let len = super::utf16_len(text);
    let n = super::utf16_len(pattern);
    let last = len.checked_sub(n)?;
    if n == 0 { return Some(pos.min(len)); }
    if text.width() <= 2 && pattern.width() <= 2 {
        use super::search::{Direction, find_range};
        return if BACK {
            find_range(text, pattern, 0, pos.min(last) + n, Direction::Reverse)
        } else {
            find_range(text, pattern, pos, len, Direction::Forward)
        };
    }
    if !BACK && pos > last { return None; }
    let mut start = pos.min(last);
    if BACK && pattern.width() == 1 && let Some((points, index)) = text.utf16() {
        // A Latin-1 needle never matches either half of an astral character.
        // Search canonical units and convert the hit back to UTF-16 only once.
        let (at, low) = locate(points, index, start)?;
        let offset = start - usize::from(low);
        let end = at.saturating_add(n).min(points.len());
        let hit = super::search::find_range(text, pattern, 0, end, super::search::Direction::Reverse)?;
        return Some(if hit >= at {
            offset + (hit - at) + count_astral(&points[at..hit])
        } else {
            offset - (at - hit) - count_astral(&points[hit..at])
        });
    }
    let mut hay = Cursor::at(text, if BACK { start + n } else { start });
    let mut pat = Cursor { text: pattern, at: if BACK { super::len(pattern) } else { 0 }, low: false };
    let first = pat.step::<BACK>()?;
    loop {
        if hay.step::<BACK>() == Some(first) && hay.matches::<BACK>(pat) {
            return Some(start);
        }
        if BACK {
            start = start.checked_sub(1)?;
        } else if start == last {
            return None;
        } else {
            start += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{AtomicU32, Relaxed, Str, Utf16Index, astral_count, locate};

    /// The `UTF-16` unit at `offset` from [`locate`], as `charCodeAt` computes it.
    fn unit(units: &[u32], index: &Utf16Index, offset: usize) -> Option<u16> {
        let (at, low) = locate(units, index, offset)?;
        let cp = units[at];
        Some(if cp <= 0xFFFF {
            cp as u16
        } else if low {
            (0xDC00 | ((cp - 0x1_0000) & 0x3FF)) as u16
        } else {
            (0xD800 | ((cp - 0x1_0000) >> 10)) as u16
        })
    }

    /// Every offset of `text` (one past the end included) visited in `order` through one
    /// index, against `encode_utf16`.
    fn check(text: &str, order: impl IntoIterator<Item = usize>) {
        let units: Vec<u32> = text.chars().map(u32::from).collect();
        let expected: Vec<u16> = text.encode_utf16().collect();
        let index = Utf16Index::new();
        for offset in order {
            assert_eq!(
                unit(&units, &index, offset),
                expected.get(offset).copied(),
                "{text:?} at {offset}"
            );
        }
        assert_eq!(
            units.len() + astral_count(&units, &index, &AtomicU32::new(Str::UTF16_COMPLEX)),
            expected.len(),
            "{text:?}"
        );
    }

    const TEXTS: [&str; 5] = [
        "\u{1f600}",
        "a\u{1f600}b",
        "\u{1f600}\u{1f600}",
        "\u{10ffff}\u{e9}\u{10000}xy\u{1f600}z",
        "abcdefghij\u{1f600}klmnopqrstuvwxyz\u{1f601}\u{1f602}0123456789",
    ];

    #[test]
    fn forward_backward_and_jumping_lookups_match_utf16() {
        for text in TEXTS {
            let length = text.encode_utf16().count();
            check(text, 0..=length);
            check(text, (0..=length).rev());
            // Jumps both ways across the cursor, nearer to it and nearer to the start.
            check(text, (0..=length).map(|i| (i * 7 + 3) % (length + 1)));
            check(
                text,
                [
                    length,
                    1,
                    length - 1,
                    0,
                    length / 2,
                    length / 2 + 1,
                    length / 3,
                ],
            );
        }
    }

    #[test]
    fn counted_astral_offsets_include_both_surrogates_and_preserve_lone_units() {
        // The prefix and both offsets of the first astral have to work even when a
        // preceding lookup sought to the far end of a multi-astral text.
        for extra in [0xffff, 0x10000] {
            let units = [0xd800, 0x20, 0x1f642, 0x61, extra, 0xdfff];
            let mut expected = vec![0xd800, 0x20, 0xd83d, 0xde42, 0x61];
            if extra == 0xffff { expected.push(0xffff); } else { expected.extend([0xd800, 0xdc00]); }
            expected.push(0xdfff);
            let index = Utf16Index::new();
            let back = AtomicU32::new(Str::UTF16_COMPLEX);
            assert_eq!(units.len() + astral_count(&units, &index, &back), expected.len());
            assert_eq!(back.load(Relaxed), if extra == 0xffff { 4 } else { Str::UTF16_COMPLEX });
            for at in (0..=expected.len()).rev().chain(0..=expected.len()) {
                assert_eq!(unit(&units, &index, at), expected.get(at).copied());
            }
        }
    }

    #[test]
    fn counted_text_without_astral_code_points_maps_offsets_directly() {
        let units = [0x41, 0xFFFF, 0xD800];
        let index = Utf16Index::new();
        let back = AtomicU32::new(Str::UTF16_COMPLEX);
        assert_eq!(astral_count(&units, &index, &back), 0);
        assert_eq!(back.load(Relaxed), 0);
        assert_eq!(locate(&units, &index, 2), Some((2, false)));
        assert_eq!(locate(&units, &index, 3), None);
    }
}
