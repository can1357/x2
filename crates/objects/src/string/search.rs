use core::convert::Infallible;

use abi::Value;
use memchr::memmem;
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
use memchr::arch::aarch64::neon::packedpair::Finder as PairFinder;
#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
use memchr::arch::x86_64::sse2::packedpair::Finder as PairFinder;

use crate::layout::equal_bytes;
use crate::{Exc, Gc, PyResult, Rt, Slot, int, number, tuple};

use super::{Str, exact, len, maximum_for, receiver, substring};

#[derive(Clone, Copy)]
/// Select the first or last occurrence without boolean mode parameters.
pub(super) enum Direction {
    /// Search from the beginning.
    Forward,
    /// Search from the end.
    Reverse,
}

/// A view of the PEP 393 payload as raw code units, never decoded as UTF.
pub(super) enum Units<'a> {
    Narrow(&'a [u8]),
    Two(&'a [u16]),
    Four(&'a [u32]),
}

pub(super) fn units(text: &Str) -> Units<'_> {
    let length = text.length.get();
    // SAFETY: the immutable payload is initialized and aligned for its width,
    // and the returned slice cannot outlive the string.
    unsafe {
        match text.width() {
            1 => Units::Narrow(core::slice::from_raw_parts(text.payload(), length)),
            2 => Units::Two(core::slice::from_raw_parts(text.payload().cast(), length)),
            _ => Units::Four(core::slice::from_raw_parts(text.payload().cast(), length)),
        }
    }
}

/// Search a code-point interval using raw-unit search; an empty needle matches at the
/// interval's first (`Forward`) or last (`Reverse`) boundary.
pub(super) fn find_range(
    text: Gc<Str>,
    needle: Gc<Str>,
    start: usize,
    end: usize,
    direction: Direction,
) -> Option<usize> {
    if start > end || end > len(text) {
        return None;
    }
    if len(needle) == 0 {
        return Some(match direction {
            Direction::Forward => start,
            Direction::Reverse => end,
        });
    }
    // indexOf and includes need one match, not an iterator over all of them.
    // For Latin-1 the byte offset is already the requested code-point offset.
    if matches!(direction, Direction::Forward)
        && let (Some(haystack), Some(pattern)) = (text.narrow(), needle.narrow())
    {
        let haystack = &haystack[start..end];
        let at = find_bytes(haystack, pattern);
        return at.map(|at| start + at);
    }
    // A short Latin-1 needle fits in registers or a small stack array. Widen it
    // once, not at every candidate position in the UCS-2/UCS-4 haystack.
    if let Some(bytes) = needle.narrow()
        && bytes.len() <= 8
    {
        macro_rules! short_wide {
            ($hay:expr, $unit:ty, $encoding:ty) => {{
                let mut widened = [0 as $unit; 8];
                let pat = &mut widened[..bytes.len()];
                for (dst, &src) in pat.iter_mut().zip(bytes) { *dst = <$unit>::from(src); }
                let hay = &$hay[start..end];
                let hit = match direction {
                    Direction::Forward => xutf::find::<$encoding>(hay, pat),
                    Direction::Reverse => xutf::rfind::<$encoding>(hay, pat),
                };
                return hit.map(|at| start + at);
            }};
        }
        if let Some(hay) = text.ucs2() { short_wide!(hay, u16, xutf::Utf16<false>); }
        if let Some(hay) = text.ucs4() { short_wide!(hay, u32, xutf::Utf32<false>); }
    }
    let mut found = None;
    let Ok(()) = occurrences::<Infallible>(text, needle, start, end, direction, |at| {
        found = Some(at);
        Ok(false)
    });
    found
}

/// One forward Latin-1 match. Empty patterns match at the current boundary.
#[inline]
pub(super) fn find_bytes(haystack: &[u8], pattern: &[u8]) -> Option<usize> {
    match pattern {
        [] => Some(0),
        [unit] => {
            // Resumed searches often match at the first byte. For a near hit
            // find the first zero lane of a single word rather than setting
            // up a vector search; the remainder still uses memchr.
            if haystack.first() == Some(unit) { return Some(0); }
            let Some(word) = haystack.first_chunk::<8>() else {
                return haystack.iter().position(|x| x == unit);
            };
            let diff = u64::from_le_bytes(*word) ^ u64::from_le_bytes([*unit; 8]);
            let hits = diff.wrapping_sub(0x0101_0101_0101_0101) & !diff & 0x8080_8080_8080_8080;
            if hits != 0 { return Some((hits.trailing_zeros() / 8) as usize); }
            memchr::memchr(*unit, &haystack[8..]).map(|at| 8 + at)
        }
        _ if pattern.len() > haystack.len() => None,
        _ if haystack.len() < 64 => short_find(haystack, pattern),
        _ => memmem::find(haystack, pattern),
    }
}

/// Calls `visit` with the code-point offset of each non-overlapping occurrence of the
/// nonempty `needle` in code points `start..end` of `text`, leftmost first (`Forward`) or
/// rightmost first (`Reverse`), until it returns `false` or an error.
///
/// Width-1 strings search with `memchr` (one unit) or `memmem`; equal wider widths with
/// raw-unit search. A needle holding a code point the text's storage cannot hold never
/// matches; a narrower needle in a wider text is compared unit by unit.
#[inline]
pub(super) fn occurrences<E>(
    text: Gc<Str>,
    needle: Gc<Str>,
    start: usize,
    end: usize,
    direction: Direction,
    mut visit: impl FnMut(usize) -> Result<bool, E>,
) -> Result<(), E> {
    debug_assert!(len(needle) > 0);
    if start > end
        || end > len(text)
        || len(needle) > end - start
        || maximum_for(needle) > maximum_for(text)
    {
        return Ok(());
    }
    macro_rules! wide {
        ($haystack:expr, $needle:expr, $encoding:ty) => {{
            let (haystack, needle) = ($haystack, $needle);
            match direction {
                Direction::Forward => {
                    let mut at = start;
                    while let Some(found) = xutf::find::<$encoding>(&haystack[at..end], needle) {
                        if !visit(at + found)? {
                            break;
                        }
                        at += found + needle.len();
                    }
                }
                Direction::Reverse => {
                    let mut stop = end;
                    while let Some(found) = xutf::rfind::<$encoding>(&haystack[start..stop], needle)
                    {
                        if !visit(start + found)? {
                            break;
                        }
                        stop = start + found;
                    }
                }
            }
            Ok(())
        }};
    }
    match (units(&text), units(&needle)) {
        (Units::Narrow(haystack), Units::Narrow(needle)) => {
            narrow_occurrences(&haystack[start..end], needle, start, direction, visit)
        }
        (Units::Two(haystack), Units::Two(needle)) => wide!(haystack, needle, xutf::Utf16<false>),
        (Units::Four(haystack), Units::Four(needle)) => {
            wide!(haystack, needle, xutf::Utf32<false>)
        }
        (Units::Two(haystack), Units::Narrow(needle)) => {
            mixed_occurrences(haystack, needle, start, end, direction, visit)
        }
        (Units::Four(haystack), Units::Narrow(needle)) => {
            mixed_occurrences(haystack, needle, start, end, direction, visit)
        }
        (Units::Four(haystack), Units::Two(needle)) => {
            mixed_occurrences(haystack, needle, start, end, direction, visit)
        }
        // The needle is wider than the text: excluded by the maximum test above.
        _ => Ok(()),
    }
}

/// The offsets of `unit` in Latin-1 `haystack`, ascending, found a word at a time with no
/// call per hit: for hits up to a few dozen units apart (the words of a line, the fields of
/// a record), where `memchr`'s iterator spends more on restarting after each hit than on
/// searching. Hits farther apart are `memchr`'s to find, 16 or more units per step.
pub(super) struct DenseHits<'a> {
    haystack: &'a [u8],
    /// `unit` in every byte lane.
    lanes: u64,
    unit: u8,
    /// The offset of the word `pending` came from, and of the first unit not yet examined.
    base: usize,
    next: usize,
    /// The high bit of each lane of that word that holds `unit` and is not yet returned.
    pending: u64,
}

impl<'a> DenseHits<'a> {
    /// The mean distance between hits below which this scan is used instead of `memchr`'s
    /// iterator: measured faster at 5, 24 and 40 units per piece of a split, equal at 80.
    pub(super) const MEAN_GAP: usize = 64;

    #[inline]
    pub(super) const fn new(haystack: &'a [u8], unit: u8) -> Self {
        Self {
            haystack,
            lanes: u64::from_ne_bytes([unit; 8]),
            unit,
            base: 0,
            next: 0,
            pending: 0,
        }
    }
}

impl Iterator for DenseHits<'_> {
    type Item = usize;

    #[inline]
    fn next(&mut self) -> Option<usize> {
        const LOW: u64 = 0x7F7F_7F7F_7F7F_7F7F;
        while self.pending == 0 {
            let rest = self.haystack.get(self.next..)?;
            let word = match rest.first_chunk::<8>() {
                Some(word) => *word,
                None if rest.is_empty() => return None,
                None => {
                    // The last partial word, padded with a unit that never matches.
                    let mut padded = [!self.unit; 8];
                    padded[..rest.len()].copy_from_slice(rest);
                    padded
                }
            };
            // A lane is zero where the word holds `unit`; this marks exactly the zero lanes.
            let lanes = u64::from_le_bytes(word) ^ self.lanes;
            self.pending = !(((lanes & LOW) + LOW) | lanes | LOW);
            self.base = self.next;
            self.next += 8;
        }
        let found = self.base + (self.pending.trailing_zeros() / 8) as usize;
        self.pending &= self.pending - 1;
        Some(found)
    }
}

/// [`occurrences`] over Latin-1 units, offsets reported from `base`: `memchr` for a
/// one-unit needle, a short scan below 64 units (where a prepared
/// finder or a rolling hash costs more than it saves), `memmem` otherwise.
#[inline]
fn narrow_occurrences<E>(
    haystack: &[u8],
    needle: &[u8],
    base: usize,
    direction: Direction,
    mut visit: impl FnMut(usize) -> Result<bool, E>,
) -> Result<(), E> {
    macro_rules! each {
        ($positions:expr) => {
            for found in $positions {
                if !visit(base + found)? {
                    break;
                }
            }
        };
    }
    match (direction, needle) {
        (Direction::Forward, &[unit]) => each!(memchr::memchr_iter(unit, haystack)),
        (Direction::Reverse, &[unit]) => each!(memchr::memrchr_iter(unit, haystack)),
        (Direction::Forward, _) if haystack.len() < 64 => {
            let mut at = 0;
            while let Some(skip) = short_find(&haystack[at..], needle) {
                at += skip;
                if !visit(base + at)? {
                    break;
                }
                at += needle.len();
            }
        }
        (Direction::Reverse, _) if haystack.len() < 64 => {
            let mut stop = haystack.len();
            while let Some(found) = short_rfind(haystack, needle, stop) {
                if !visit(base + found)? {
                    break;
                }
                stop = found;
            }
        }
        (Direction::Forward, _) => each!(memmem::find_iter(haystack, needle)),
        (Direction::Reverse, _) => each!(memmem::rfind_iter(haystack, needle)),
    }
    Ok(())
}

/// The first offset where the nonempty `needle` occurs in `hay`:
/// filter a block of candidate starts by the first and last bytes at once. This avoids
/// the setup cost of a prepared searcher without a branch per byte on misses.
fn short_find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    let (&first, &last) = (needle.first()?, needle.last()?);
    let count = hay.len().checked_sub(needle.len())? + 1;
    let matches = |at: usize| {
        // SAFETY: at is in 0..count: a full needle fits.
        unsafe { equal_bytes(hay.as_ptr().add(at), needle.as_ptr(), needle.len()) }
    };
    if hay.first() == Some(&first) && matches(0) { return Some(0); }
    if count == 1 { return None; }
    #[cfg(any(
        all(target_arch = "aarch64", target_feature = "neon"),
        all(target_arch = "x86_64", target_feature = "sse2"),
    ))]
    if count >= 16
        && let Ok(end) = u8::try_from(needle.len() - 1)
        && let Some(pair) = memchr::arch::all::packedpair::Pair::with_indices(needle, 0, end)
        && let Some(finder) = PairFinder::with_pair(needle, pair)
    {
        // Two splats, no needle ranking or searcher selection. Sixteen complete
        // candidates guarantee both vector loads fit, including the last-byte load.
        return finder.find(hay, needle);
    }
    if hay.len() < 8 {
        return (0..count).find(|&i| hay[i] == first && matches(i));
    }
    let heads = u64::from_le_bytes([first; 8]);
    let tails = u64::from_le_bytes([last; 8]);
    let word = |i: usize| {
        // SAFETY: each caller starts at most hay.len() - 8 bytes into hay.
        u64::from_le(unsafe { hay.as_ptr().add(i).cast::<u64>().read_unaligned() })
    };
    let mut start = 0;
    loop {
        let mut diff = word(start) ^ heads;
        if count >= 8 {
            diff |= word(start + needle.len() - 1) ^ tails;
        }
        let mut bits = diff.wrapping_sub(0x0101_0101_0101_0101) & !diff & 0x8080_8080_8080_8080;
        while bits != 0 {
            let i = start + (bits.trailing_zeros() / 8) as usize;
            if i >= count { return None; }
            if matches(i) { return Some(i); }
            bits &= bits - 1;
        }
        if start + 8 >= count { return None; }
        // Include any tail by overlapping the last full word, instead of
        // scanning as many as seven more candidate positions byte by byte.
        start = (start + 8).min(count - 8);
    }
}

/// The last offset where the nonempty `needle` occurs in `haystack` ending at or before
/// `stop`, comparing the leading byte before the rest.
fn short_rfind(haystack: &[u8], needle: &[u8], stop: usize) -> Option<usize> {
    let (&first, rest) = needle.split_first()?;
    let last = stop.checked_sub(needle.len())?;
    (0..=last)
        .rev()
        .find(|&at| haystack[at] == first && haystack[at + 1..at + needle.len()] == *rest)
}

/// [`occurrences`] of a needle stored narrower than the text, comparing code units as
/// code points at each candidate offset.
fn mixed_occurrences<H, N, E>(
    haystack: &[H],
    needle: &[N],
    start: usize,
    end: usize,
    direction: Direction,
    mut visit: impl FnMut(usize) -> Result<bool, E>,
) -> Result<(), E>
where
    H: Copy + Into<u32>,
    N: Copy + Into<u32>,
{
    let width = needle.len();
    let matches = |at: usize| {
        haystack[at..at + width]
            .iter()
            .zip(needle)
            .all(|(&unit, &expected)| unit.into() == expected.into())
    };
    match direction {
        Direction::Forward => {
            let mut at = start;
            while at + width <= end {
                if matches(at) {
                    if !visit(at)? {
                        break;
                    }
                    at += width;
                } else {
                    at += 1;
                }
            }
        }
        Direction::Reverse => {
            let mut stop = end;
            while stop >= start + width {
                if matches(stop - width) {
                    if !visit(stop - width)? {
                        break;
                    }
                    stop -= width;
                } else {
                    stop -= 1;
                }
            }
        }
    }
    Ok(())
}

/// The number of non-overlapping occurrences of `needle` in code points `start..end`
/// of `text`. An empty needle counts boundaries; a one-unit needle uses a vectorised pass.
pub fn count_range(text: Gc<Str>, needle: Gc<Str>, start: usize, end: usize) -> usize {
    if start > end || end > len(text) {
        return 0;
    }
    if len(needle) == 0 {
        return end - start + 1;
    }
    if maximum_for(needle) > maximum_for(text) {
        return 0;
    }
    if len(needle) == 1 {
        let unit = super::code_point_at(needle, 0);
        return match units(&text) {
            Units::Narrow(haystack) => {
                memchr::memchr_iter(unit as u8, &haystack[start..end]).count()
            }
            Units::Two(haystack) => haystack[start..end]
                .iter()
                .filter(|&&found| u32::from(found) == unit)
                .count(),
            Units::Four(haystack) => haystack[start..end]
                .iter()
                .filter(|&&found| found == unit)
                .count(),
        };
    }
    let mut count = 0;
    let Ok(()) = occurrences::<Infallible>(text, needle, start, end, Direction::Forward, |_| {
        count += 1;
        Ok(true)
    });
    count
}

fn endpoint(rt: &mut Rt, value: Value, length: usize, default: usize) -> PyResult<usize> {
    if value.is_none() || value.is_missing() {
        return Ok(default);
    }
    if !value.is_int_or_bool()
        && !value.is_bigint()
        && rt.type_of(value).slot(Slot::Index).is_none()
    {
        return Err(rt.raise(
            Exc::TypeError,
            "slice indices must be integers or have an __index__ method",
        ));
    }
    let value = number::index_isize(rt, value, None)?;
    Ok(if value < 0 {
        value.saturating_add(length as isize).max(0) as usize
    } else {
        value as usize
    })
}

fn bounds(rt: &mut Rt, text: Gc<Str>, args: &[Value]) -> PyResult<(usize, usize)> {
    let start = endpoint(
        rt,
        args.get(1).copied().unwrap_or(Value::MISSING),
        len(text),
        0,
    )?;
    let end = endpoint(
        rt,
        args.get(2).copied().unwrap_or(Value::MISSING),
        len(text),
        len(text),
    )?
    .min(len(text));
    Ok((start, end))
}

fn needle(rt: &mut Rt, value: Value, method: &str) -> PyResult<Gc<Str>> {
    Gc::downcast(value).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format_args!(
                "{method}() argument 1 must be str, not {}",
                rt.arg_type_name(value)
            ),
        )
    })
}

#[derive(Clone, Copy)]
enum Missing {
    Sentinel,
    Raise,
}

fn search(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    method: &str,
    direction: Direction,
    missing: Missing,
) -> PyResult<Value> {
    let text = receiver(this);
    let needle = needle(rt, args[0], method)?;
    let (start, end) = bounds(rt, text, args)?;
    let found = find_range(text, needle, start, end, direction);
    if matches!(missing, Missing::Raise) && found.is_none() {
        return Err(rt.raise(Exc::ValueError, "substring not found"));
    }
    int::from_i64(rt, found.map_or(-1, |index| index as i64))
}

/// Native find method.
pub(super) fn find(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    search(
        rt,
        this,
        args,
        "find",
        Direction::Forward,
        Missing::Sentinel,
    )
}
/// Native reverse-find method.
pub(super) fn rfind(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    search(
        rt,
        this,
        args,
        "rfind",
        Direction::Reverse,
        Missing::Sentinel,
    )
}
/// Native index method, raising for absent substrings.
pub(super) fn index(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    search(rt, this, args, "index", Direction::Forward, Missing::Raise)
}
/// Native reverse-index method.
pub(super) fn rindex(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    search(rt, this, args, "rindex", Direction::Reverse, Missing::Raise)
}

/// Count non-overlapping matches, including empty-needle boundary semantics.
pub(super) fn count(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let text = receiver(this);
    let needle = needle(rt, args[0], "count")?;
    let (start, end) = bounds(rt, text, args)?;
    int::from_i64(rt, count_range(text, needle, start, end) as i64)
}

fn affix_matches(
    text: Gc<Str>,
    affix: Gc<Str>,
    start: usize,
    end: usize,
    direction: Direction,
) -> bool {
    if start > end || len(affix) > end - start {
        return false;
    }
    let offset = match direction {
        Direction::Forward => start,
        Direction::Reverse => end - len(affix),
    };
    let width = text.width();
    if affix.width() == width {
        // SAFETY: `offset + len(affix) <= end <= len(text)`, so both ranges lie within the
        // initialised payloads.
        return unsafe {
            equal_bytes(
                text.payload().add(offset * width),
                affix.payload(),
                len(affix) * width,
            )
        };
    }
    // A wider affix holds a code point the text's storage cannot.
    affix.width() < width
        && (0..len(affix)).all(|index| text.point(offset + index) == affix.point(index))
}

fn affix(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    method: &str,
    direction: Direction,
) -> PyResult<Value> {
    let text = receiver(this);
    let (start, end) = bounds(rt, text, args)?;
    if let Some(affixes) = Gc::<tuple::Tuple>::downcast(args[0]) {
        // Nothing in the loop runs Python, so the immutable items are read in place.
        for &value in tuple::as_slice(&affixes) {
            let Some(affix) = Gc::<Str>::downcast(value) else {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!(
                        "tuple for {method} must only contain str, not {}",
                        rt.type_name(value)
                    ),
                ));
            };
            if affix_matches(text, affix, start, end, direction) {
                return Ok(Value::TRUE);
            }
        }
        return Ok(Value::FALSE);
    }
    let Some(affix) = Gc::<Str>::downcast(args[0]) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "{method} first arg must be str or a tuple of str, not {}",
                rt.type_name(args[0])
            ),
        ));
    };
    Ok(Value::from_bool(affix_matches(
        text, affix, start, end, direction,
    )))
}
/// Test a prefix or a lazily validated tuple of prefixes.
pub(super) fn startswith(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    affix(rt, this, args, "startswith", Direction::Forward)
}
/// Test a suffix or a lazily validated tuple of suffixes.
pub(super) fn endswith(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    affix(rt, this, args, "endswith", Direction::Reverse)
}

fn remove(rt: &mut Rt, this: Value, value: Value, direction: Direction) -> PyResult<Value> {
    let text = receiver(this);
    let method = match direction {
        Direction::Forward => "removeprefix",
        Direction::Reverse => "removesuffix",
    };
    let affix = Gc::<Str>::downcast(value).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format_args!(
                "{method}() argument must be str, not {}",
                rt.arg_type_name(value)
            ),
        )
    })?;
    if affix_matches(text, affix, 0, len(text), direction) {
        match direction {
            Direction::Forward => substring(rt, text, len(affix), len(text)),
            Direction::Reverse => substring(rt, text, 0, len(text) - len(affix)),
        }
    } else {
        exact(rt, text)
    }
}
/// Remove one matching prefix.
pub(super) fn removeprefix(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    remove(rt, this, value, Direction::Forward)
}
/// Remove one matching suffix, without treating an empty suffix as a slice endpoint.
pub(super) fn removesuffix(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    remove(rt, this, value, Direction::Reverse)
}

/// Replace disjoint occurrences, accepting count as a positional or keyword argument.
pub(super) fn replace(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let args =
        super::methods::arguments(rt, args, kwnames, "replace", &["old", "new", "count"], 2, 2)?;
    let old = needle(rt, args[0], "replace")?;
    let new = Gc::<Str>::downcast(args[1]).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format_args!(
                "replace() argument 2 must be str, not {}",
                rt.arg_type_name(args[1])
            ),
        )
    })?;
    let maximum = if args[2].is_missing() {
        -1
    } else {
        super::methods::ssize(rt, args[2])?
    };
    let remaining = if maximum < 0 {
        usize::MAX
    } else {
        maximum as usize
    };
    let text = receiver(this);
    if remaining == 0 || super::eq(old, new) {
        return exact(rt, text);
    }
    let count = if len(old) == 0 {
        remaining.min(len(text) + 1)
    } else {
        let mut count = 0;
        let Ok(()) = occurrences::<Infallible>(text, old, 0, len(text), Direction::Forward, |_| {
            count += 1;
            Ok(count < remaining)
        });
        count
    };
    if count == 0 {
        return exact(rt, text);
    }
    // At most `len(text)` code points are replaced, so the subtraction cannot wrap.
    let Some(length) = count
        .checked_mul(len(new))
        .and_then(|inserted| (len(text) - count * len(old)).checked_add(inserted))
        .filter(|&length| isize::try_from(length).is_ok())
    else {
        return Err(rt.raise(Exc::OverflowError, "replace string is too long"));
    };
    if length == 0 {
        return Ok(rt.shared.get_mut().consts.empty_str);
    }
    let (text_maximum, new_maximum) = (maximum_for(text), maximum_for(new));
    let maximum = if text_maximum <= new_maximum || maximum_for(old) < text_maximum {
        // The text's widest code points are all kept, or none is wider than `new`'s.
        text_maximum.max(new_maximum)
    } else {
        kept_maximum(text, old, count).max(new_maximum)
    };
    let result = super::unfilled_allocation(rt, length, maximum)?;
    let mut at = 0;
    if len(old) == 0 {
        for index in 0..count {
            super::copy_into(result, at, new);
            at += len(new);
            if index < len(text) {
                super::copy_range(result, at, text, index, index + 1);
                at += 1;
            }
        }
        super::copy_range(result, at, text, count.min(len(text)), len(text));
    } else {
        let mut position = 0;
        let Ok(()) = leftmost::<Infallible>(text, old, count, |found| {
            super::copy_range(result, at, text, position, found);
            at += found - position;
            super::copy_into(result, at, new);
            at += len(new);
            position = found + len(old);
            Ok(())
        });
        super::copy_range(result, at, text, position, len(text));
    }
    Ok(result.value(rt))
}

/// Calls `visit` with the offset of each of the first `count` non-overlapping occurrences
/// of the nonempty `needle` in `text`, leftmost first, stopping at its first error.
#[inline]
pub(super) fn leftmost<E>(
    text: Gc<Str>,
    needle: Gc<Str>,
    count: usize,
    mut visit: impl FnMut(usize) -> Result<(), E>,
) -> Result<(), E> {
    if count == 0 {
        return Ok(());
    }
    let mut left = count;
    occurrences(text, needle, 0, len(text), Direction::Forward, |found| {
        visit(found)?;
        left -= 1;
        Ok(left > 0)
    })
}

/// The largest code point of `text` outside the first `count` occurrences of the nonempty
/// `old`.
fn kept_maximum(text: Gc<Str>, old: Gc<Str>, count: usize) -> u32 {
    let span = |start: usize, end: usize| match units(&text) {
        Units::Narrow(units) => units[start..end].iter().copied().max().map_or(0, u32::from),
        Units::Two(units) => units[start..end].iter().copied().max().map_or(0, u32::from),
        Units::Four(units) => units[start..end].iter().copied().max().unwrap_or(0),
    };
    let (mut maximum, mut position) = (0, 0);
    let Ok(()) = leftmost::<Infallible>(text, old, count, |found| {
        maximum = maximum.max(span(position, found));
        position = found + len(old);
        Ok(())
    });
    maximum.max(span(position, len(text)))
}

#[cfg(test)]
mod tests {
    use super::{DenseHits, short_find, short_rfind};

    #[test]
    fn dense_hits_match_a_scan_at_every_density_and_length() {
        // Dense and sparse hits, high-bit and 0x00/0x01-adjacent units (the lanes a
        // borrow could smear), at every length across word boundaries and partial words.
        for period in [1, 2, 3, 7, 8, 9, 16, 17, 25, 40, 1000] {
            for unit in [b' ', 0x00, 0x01, 0x7f, 0x80, 0xff] {
                let mut hay = Vec::new();
                for length in 0..90 {
                    let expected: Vec<usize> =
                        hay.iter().enumerate().filter(|&(_, &b)| b == unit).map(|(at, _)| at).collect();
                    assert_eq!(DenseHits::new(&hay, unit).collect::<Vec<_>>(), expected, "{period} {unit} {length}");
                    let filler = if length % 5 == 0 { unit ^ 0x01 } else { unit ^ 0x80 };
                    hay.push(if length % period == period / 2 { unit } else { filler });
                }
            }
        }
    }

    #[test]
    fn short_find_checks_packed_candidates_and_partial_words() {
        // Same ends with different middles, high bytes and adjacent zero/one
        // differences exercise the packed filter, including borrow false positives.
        let hay = b"\xffaba\xfeaba\xffaca\xfeaca\xffaba\xffaba\xffac";
        for width in 1..=hay.len() {
            for needle in hay.windows(width) {
                for from in 0..=hay.len() {
                    let expected = hay[from..].windows(width).position(|w| w == needle);
                    assert_eq!(short_find(&hay[from..], needle), expected);
                    assert_eq!(super::find_bytes(&hay[from..], needle), expected);
                }
            }
        }
    }

    #[test]
    fn packed_pairs_keep_the_first_full_match_in_overlapping_vector_tails() {
        let mut hay = [b'a'; 63];
        let needle = b"aba";
        // All the 'aaa' candidates pass the two-byte filter. A real match may
        // straddle any block boundary, and may be the last candidate in a tail.
        for start in 0..=hay.len() - needle.len() {
            hay[start + 1] = b'b';
            for end in needle.len()..=hay.len() {
                let expected = (start + needle.len() <= end).then_some(start);
                assert_eq!(short_find(&hay[..end], needle), expected);
            }
            hay[start + 1] = b'a';
        }
    }

    #[test]
    fn short_scans_find_every_occurrence_from_both_ends() {
        let haystack = b"abcabcab";
        assert_eq!(short_find(haystack, b"ab"), Some(0));
        assert_eq!(short_find(&haystack[1..], b"ab"), Some(2));
        assert_eq!(short_find(&haystack[4..], b"ab"), Some(2));
        assert_eq!(short_find(&haystack[7..], b"ab"), None);
        assert_eq!(short_find(haystack, b"cab"), Some(2));
        assert_eq!(short_find(haystack, b"abcabcabc"), None);
        assert_eq!(short_find(haystack, b""), None);
        assert_eq!(short_rfind(haystack, b"ab", 8), Some(6));
        assert_eq!(short_rfind(haystack, b"ab", 7), Some(3));
        assert_eq!(short_rfind(haystack, b"ab", 1), None);
        assert_eq!(short_rfind(haystack, b"bca", 8), Some(4));
        assert_eq!(short_rfind(haystack, b"abcabcab", 8), Some(0));
    }
}
