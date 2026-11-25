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

use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use xutf::{Utf16, Utf32, unit_offset};

use crate::Gc;
use super::Str;

/// The `UTF-16` lookup cache of a four-byte string. All zeros (a fresh allocation) is empty.
/// Every field is only a cache; atomics so that a reader on another thread sees a whole
/// cursor.
#[repr(C)]
pub(super) struct Utf16Index {
    /// Low half: one more than the astral count, or zero if not counted. High half:
    /// the first astral position (saturated). Read both facts in one relaxed load.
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

/// Each stored code point contributes one UTF-16 unit, plus one if it is outside the BMP.
#[inline]
fn count_astral(units: &[u32]) -> usize {
    units.iter().map(|&cp| usize::from(cp > 0xFFFF)).sum()
}

/// The astral code points of `units`, counted once into `index`.
pub(super) fn astral_count(units: &[u32], index: &Utf16Index) -> usize {
    let known = index.astral.load(Relaxed) as u32;
    if known != 0 {
        return known as usize - 1;
    }
    let first = units.iter().position(|&cp| cp > 0xffff);
    let count = first.map_or(0, |at| 1 + count_astral(&units[at + 1..]));
    if let Ok(stored) = u32::try_from(count + 1) {
        let position = u32::try_from(first.unwrap_or(0)).unwrap_or(u32::MAX);
        index.astral.store(u64::from(position) << 32 | u64::from(stored), Relaxed);
    }
    count
}

/// The code point holding the `UTF-16` offset `offset` of `units`, and whether `offset` is
/// the low half of its surrogate pair; `None` past the end.
#[inline]
pub(super) fn locate(units: &[u32], index: &Utf16Index, offset: usize) -> Option<(usize, bool)> {
    let known = index.astral.load(Relaxed);
    let count_plus_one = known as u32;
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

/// Slice by UTF-16 offsets, including either half of a surrogate pair. A four-byte
/// partial range decodes only the requested units, never the rest of the subject.
pub fn substring(rt: &mut crate::Rt, text: Gc<Str>, start: usize, end: usize) -> crate::PyResult<abi::Value> {
    let size = super::utf16_len(text);
    assert!(start <= end && end <= size);
    if text.width() <= 2 {
        return super::substring(rt, text, start, end);
    }
    if start == 0 && end == size { return super::exact(rt, text); }
    if start == end { return super::substring(rt, text, 0, 0); }
    let lo = Cursor::at(text, start);
    if !lo.low {
        let hi = Cursor::at(text, end);
        if !hi.low {
            let points = &text.ucs4().expect("four-byte string")[lo.at..hi.at];
            let maximum = *points.iter().max().expect("nonempty range");
            // JS-native text already holds each valid pair as a single scalar.
            // Python interop can supply adjacent lone halves; those must still
            // be decoded as a pair, as in the split-boundary fallback below.
            if maximum < 0xd800 || !points.windows(2).any(|p|
                super::is_high_surrogate(p[0]) && super::is_low_surrogate(p[1]))
            {
                let result = super::from_known(rt, points, maximum);
                core::hint::black_box(text);
                return result;
            }
        }
    }
    let units = || {
        let mut cursor = lo;
        (start..end).map(move |_| cursor.step::<false>().expect("slice in bounds"))
    };
    from_units(rt, units)
}

/// Decode a repeatable sequence with no intermediate code-point buffer. Lone
/// surrogate units are valid, including at either cut of a substring.
pub fn from_units<I: Iterator<Item = u16>>(
    rt: &mut crate::Rt, units: impl Fn() -> I,
) -> crate::PyResult<abi::Value> {
    let points = || char::decode_utf16(units()).map(|result| match result {
        Ok(ch) => u32::from(ch),
        Err(lone) => u32::from(lone.unpaired_surrogate()),
    });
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
/// before it. One-/two-byte texts already have UTF-16 offsets. A four-byte string
/// must match even half an astral character, without allocating a transcoded copy.
#[inline]
pub fn find<const BACK: bool>(
    text: Gc<Str>, pattern: Gc<Str>, pos: usize,
) -> Option<usize> {
    if !BACK && text.width() <= 2 {
        let len = super::len(text);
        let start = pos.min(len);
        // The text's code points are UTF-16 units. Even for an astral needle,
        // its code point count is a lower bound: no need to look up either payload.
        if super::len(pattern) > len - start {
            return None;
        }
        if let (Some(hay), Some(needle)) = (text.narrow(), pattern.narrow()) {
            return super::search::find_bytes(&hay[start..], needle).map(|n| start + n);
        }
    }
    find_units::<BACK>(text, pattern, pos)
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
    if pattern.width() == 1 && let Some((points, index)) = text.utf16() {
        // A Latin-1 needle never matches either half of an astral character.
        // Search canonical units and convert the hit back to UTF-16 only once.
        let (at, low) = locate(points, index, start)?;
        let offset = start - usize::from(low);
        let (lo, hi, direction) = if BACK {
            (0, at.saturating_add(n).min(points.len()), super::search::Direction::Reverse)
        } else {
            (at + usize::from(low), points.len(), super::search::Direction::Forward)
        };
        let hit = super::search::find_range(text, pattern, lo, hi, direction)?;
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
    use super::{Utf16Index, astral_count, locate};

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
            units.len() + astral_count(&units, &index),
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
            assert_eq!(units.len() + astral_count(&units, &index), expected.len());
            for at in (0..=expected.len()).rev().chain(0..=expected.len()) {
                assert_eq!(unit(&units, &index, at), expected.get(at).copied());
            }
        }
    }

    #[test]
    fn counted_text_without_astral_code_points_maps_offsets_directly() {
        let units = [0x41, 0xFFFF, 0xD800];
        let index = Utf16Index::new();
        assert_eq!(astral_count(&units, &index), 0);
        assert_eq!(locate(&units, &index, 2), Some((2, false)));
        assert_eq!(locate(&units, &index, 3), None);
    }
}
