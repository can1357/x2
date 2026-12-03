//! Input abstraction over 1-byte (UTF-8 / Latin-1 / raw bytes), 2-byte (UCS-2 / UTF-16),
//! and 4-byte (UCS-4) subjects, plus UTF-16 surrogate-pair decoding for JS Unicode mode.

use core::cell::{Cell, OnceCell};

/// Subject encoding width and code-point decoding mode.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Encoding {
    /// 1-byte units (`&[u8]`), byte-indexed (raw bytes, Latin-1, or ASCII).
    Latin1,
    /// Valid UTF-8 (`&str`), byte-indexed; multi-byte code points decoded as needed.
    Utf8,
    /// 2-byte code units (`&[u16]`), unit-indexed, BMP / non-Unicode JS mode.
    Ucs2,
    /// 2-byte UTF-16 code units (`&[u16]`), unit-indexed, surrogate pairs combined (JS `u`/`v` mode).
    Utf16,
    /// 4-byte code points (`&[u32]`), code-point-indexed (Python UCS-4 `str`).
    Ucs4,
}

impl Encoding {
    /// Unit width in bytes (1, 2, or 4).
    #[inline]
    pub const fn unit_bytes(self) -> usize {
        match self {
            Self::Latin1 | Self::Utf8 => 1,
            Self::Ucs2 | Self::Utf16 => 2,
            Self::Ucs4 => 4,
        }
    }

    /// Maximum single-unit value (without multi-unit decoding).
    #[inline]
    pub const fn max_unit(self) -> u32 {
        match self {
            Self::Latin1 | Self::Utf8 => 0xFF,
            Self::Ucs2 | Self::Utf16 => 0xFFFF,
            Self::Ucs4 => 0x10_FFFF,
        }
    }

    /// Whether every code point occupies exactly one code unit (fixed stride).
    #[inline]
    pub const fn is_fixed_width(self) -> bool {
        matches!(self, Self::Latin1 | Self::Ucs2 | Self::Ucs4)
    }

    /// Shift amount for unit stride (`0` for 1B, `1` for 2B, `2` for 4B).
    #[inline]
    pub const fn unit_shift(self) -> u8 {
        match self {
            Self::Latin1 | Self::Utf8 => 0,
            Self::Ucs2 | Self::Utf16 => 1,
            Self::Ucs4 => 2,
        }
    }
}

/// A borrowed haystack slice with its encoding.
#[derive(Clone, Copy, Debug)]
pub enum Input<'a> {
    /// Raw bytes or Latin-1 code points (`len` units of 1 byte).
    Latin1(&'a [u8]),
    /// Valid UTF-8 string (`len` bytes; indices are byte offsets on char boundaries).
    Utf8(&'a str),
    /// Fixed-width 16-bit code units (Python UCS-2 or JS non-Unicode UTF-16).
    Ucs2(&'a [u16]),
    /// UTF-16 code units with surrogate-pair decoding (JS `u`/`v` mode).
    Utf16(&'a [u16]),
    /// Fixed-width 32-bit code points (Python UCS-4).
    Ucs4(&'a [u32]),
    /// The UTF-16 code units of UCS-4 code points, read in place and indexed by UTF-16
    /// offset (a JS string holding astral characters). Surrogate pairs combine in its
    /// [`WideUnits::pairs`] (`u`/`v`) mode. Only the portable matchers read it.
    Wide(&'a WideUnits<'a>),
}

/// UTF-16 code units over a code-point sequence, without transcoding it: positions
/// are UTF-16 offsets, and an astral code point contributes its two surrogate halves.
/// Below the first astral, offsets index the points directly; beyond it a cursor walks
/// to each lookup from the previous one, so a forward or backtracking scan costs O(1)
/// per unit and the matcher touches only the units it inspects.
#[derive(Debug)]
pub struct WideUnits<'a> {
    points: &'a [u32],
    /// UTF-16 length.
    len: usize,
    /// The first astral point (its index is also its UTF-16 offset), or `points.len()`.
    first: usize,
    /// Whether the first astral is the only one: later offsets are one past their point.
    single: bool,
    pairs: bool,
    /// A point at or after `first` and its UTF-16 offset.
    cursor: Cell<(usize, usize)>,
    /// All the units, once a matcher asks for them ([`Self::utf16`]).
    copy: OnceCell<Vec<u16>>,
}

const fn utf16_width(cp: u32) -> usize {
    if cp > 0xFFFF { 2 } else { 1 }
}

const fn is_high(unit: u32) -> bool {
    unit >= 0xD800 && unit < 0xDC00
}

const fn is_low(unit: u32) -> bool {
    unit >= 0xDC00 && unit < 0xE000
}

impl<'a> WideUnits<'a> {
    /// `points` with UTF-16 length `len`, whose first astral is `first` (or the point
    /// count). `pairs` combines surrogate pairs as JS `u`/`v` mode does.
    #[must_use]
    pub fn new(points: &'a [u32], len: usize, first: usize, pairs: bool) -> Self {
        let first = first.min(points.len());
        debug_assert!(first == points.len() || points[first] > 0xFFFF);
        Self {
            points, len, first, single: len == points.len() + 1, pairs,
            cursor: Cell::new((first, first)), copy: OnceCell::new(),
        }
    }

    /// This view with its lookup cursor at the code point `point`, which starts at UTF-16
    /// offset `offset` (a pair known to the caller, say from the string's own position
    /// cache): the first lookup near `offset` then walks from there, not from the first
    /// astral. A point before the first astral needs no cursor and is ignored.
    #[must_use]
    pub fn with_cursor(self, point: usize, offset: usize) -> Self {
        if point >= self.first && point < self.points.len() {
            debug_assert!(offset >= point);
            self.cursor.set((point, offset));
        }
        self
    }

    /// The units [`Self::utf16`] already transcoded, if any.
    #[must_use]
    pub fn copied(&self) -> Option<&[u16]> {
        self.copy.get().map(Vec::as_slice)
    }

    /// Every UTF-16 unit, transcoded once on first use: for a search that inspects so
    /// much of the subject that a native matcher over a copy is cheaper than the view.
    #[must_use]
    pub fn utf16(&self) -> &[u16] {
        self.copy.get_or_init(|| {
            let mut out = Vec::with_capacity(self.len);
            let mut rest = self.points;
            let mut bmp = self.first.min(rest.len());
            loop {
                out.extend(rest[..bmp].iter().map(|&cp| cp as u16));
                let Some(&cp) = rest.get(bmp) else { break };
                if cp > 0xFFFF {
                    let v = cp - 0x1_0000;
                    out.extend([(0xD800 | (v >> 10)) as u16, (0xDC00 | (v & 0x3FF)) as u16]);
                } else {
                    out.push(cp as u16);
                }
                rest = &rest[bmp + 1..];
                bmp = rest.iter().position(|&cp| cp > 0xFFFF).unwrap_or(rest.len());
            }
            out
        })
    }

    /// The UTF-16 length.
    #[inline]
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Whether the subject is empty.
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Whether surrogate pairs decode as one character (JS `u`/`v` mode).
    #[inline]
    #[must_use]
    pub const fn pairs(&self) -> bool {
        self.pairs
    }

    /// The point holding UTF-16 offset `pos` (at or after the first astral, below the
    /// length) and the offset where that point starts.
    fn locate(&self, pos: usize) -> (usize, usize) {
        debug_assert!(pos >= self.first && pos < self.len);
        if self.single {
            return if pos <= self.first + 1 { (self.first, self.first) } else { (pos - 1, pos) };
        }
        let (mut at, mut off) = self.cursor.get();
        if pos < off && pos - self.first < off - pos {
            (at, off) = (self.first, self.first);
        }
        while pos < off {
            at -= 1;
            off -= utf16_width(self.points[at]);
        }
        loop {
            let next = off + utf16_width(self.points[at]);
            if pos < next {
                break;
            }
            at += 1;
            off = next;
        }
        self.cursor.set((at, off));
        (at, off)
    }

    /// The code points the view reads.
    #[must_use]
    pub const fn points(&self) -> &'a [u32] {
        self.points
    }

    /// The index of the point starting at UTF-16 offset `offset` (the point count at the
    /// length), or `None` for an offset between a pair's halves or past the length.
    #[must_use]
    pub fn point_of(&self, offset: usize) -> Option<usize> {
        if offset < self.first {
            return Some(offset);
        }
        if offset >= self.len {
            return (offset == self.len).then_some(self.points.len());
        }
        let (point, start) = self.locate(offset);
        (start == offset).then_some(point)
    }

    /// The UTF-16 offset where point `point` starts (the length for the point count), walked
    /// from the lookup cursor, which it leaves there.
    #[must_use]
    pub fn offset_of(&self, point: usize) -> usize {
        if point <= self.first {
            return point;
        }
        if point >= self.points.len() {
            return self.len;
        }
        if self.single {
            return point + 1;
        }
        let (mut at, mut off) = self.cursor.get();
        if point < at && point - self.first < at - point {
            (at, off) = (self.first, self.first);
        }
        while at > point {
            at -= 1;
            off -= utf16_width(self.points[at]);
        }
        while at < point {
            off += utf16_width(self.points[at]);
            at += 1;
        }
        self.cursor.set((at, off));
        off
    }

    /// The code points holding UTF-16 offsets `start..end`: a scan for BMP characters over
    /// them is a scan of those units, without the view's per-unit lookups (an astral point
    /// cut by either end holds no BMP character).
    #[must_use]
    pub fn points_in(&self, start: usize, end: usize) -> &'a [u32] {
        let point = |pos: usize| {
            if pos < self.first {
                pos
            } else if pos >= self.len {
                self.points.len()
            } else {
                self.locate(pos).0
            }
        };
        let (from, to) = (point(start), point(end));
        self.points.get(from..to.max(from)).unwrap_or_default()
    }

    /// The first UTF-16 offset in `at..end` (else `end`) whose unit satisfies `stop`, walking
    /// the points once rather than looking each unit up; the cursor is left at the point found.
    pub(crate) fn find_unit(&self, at: usize, end: usize, stop: impl Fn(u32) -> bool) -> usize {
        let end = end.min(self.len);
        let mut pos = at;
        while pos < end && pos < self.first {
            if stop(self.points[pos]) {
                return pos;
            }
            pos += 1;
        }
        if pos >= end {
            return end;
        }
        let (mut point, mut off) = self.locate(pos);
        while off < end {
            let cp = self.points[point];
            if cp > 0xFFFF {
                let v = cp - 0x1_0000;
                for (k, unit) in [(0, 0xD800 | (v >> 10)), (1, 0xDC00 | (v & 0x3FF))] {
                    let at = off + k;
                    if at >= pos && at < end && stop(unit) {
                        self.cursor.set((point, off));
                        return at;
                    }
                }
                off += 2;
            } else {
                if off >= pos && stop(cp) {
                    self.cursor.set((point, off));
                    return off;
                }
                off += 1;
            }
            point += 1;
        }
        end
    }

    /// The UTF-16 code unit at `pos` (below the length).
    #[inline]
    #[must_use]
    pub fn unit(&self, pos: usize) -> u32 {
        if pos < self.first {
            return self.points[pos];
        }
        let (at, off) = self.locate(pos);
        let cp = self.points[at];
        if cp <= 0xFFFF {
            cp
        } else if pos == off {
            0xD800 | ((cp - 0x1_0000) >> 10)
        } else {
            0xDC00 | ((cp - 0x1_0000) & 0x3FF)
        }
    }

    /// The UTF-16 code units in `start..end`.
    pub fn units(&self, start: usize, end: usize) -> impl Iterator<Item = u16> + '_ {
        (start..end).map(|pos| self.unit(pos) as u16)
    }

    fn decode_forward(&self, pos: usize, limit: usize) -> (u32, usize) {
        let unit = if pos < self.first {
            self.points[pos]
        } else {
            let (at, off) = self.locate(pos);
            let cp = self.points[at];
            if cp > 0xFFFF {
                return if pos != off {
                    (0xDC00 | ((cp - 0x1_0000) & 0x3FF), pos + 1)
                } else if self.pairs && pos + 1 < limit {
                    (cp, pos + 2)
                } else {
                    (0xD800 | ((cp - 0x1_0000) >> 10), pos + 1)
                };
            }
            cp
        };
        // Stored surrogate halves read as the units they are, and may pair up.
        if self.pairs && is_high(unit) && pos + 1 < limit {
            let low = self.unit(pos + 1);
            if is_low(low) {
                return (0x1_0000 + ((unit - 0xD800) << 10) + (low - 0xDC00), pos + 2);
            }
        }
        (unit, pos + 1)
    }

    fn decode_backward(&self, pos: usize, floor: usize) -> (u32, usize) {
        let unit = self.unit(pos - 1);
        if self.pairs && is_low(unit) && pos >= floor + 2 {
            let high = self.unit(pos - 2);
            if is_high(high) {
                return (0x1_0000 + ((high - 0xD800) << 10) + (unit - 0xDC00), pos - 2);
            }
        }
        (unit, pos - 1)
    }
}

impl<'a> Input<'a> {
    /// The encoding of this input.
    #[inline]
    pub const fn encoding(self) -> Encoding {
        match self {
            Self::Latin1(_) => Encoding::Latin1,
            Self::Utf8(_) => Encoding::Utf8,
            Self::Ucs2(_) => Encoding::Ucs2,
            Self::Utf16(_) => Encoding::Utf16,
            Self::Ucs4(_) => Encoding::Ucs4,
            Self::Wide(w) if w.pairs => Encoding::Utf16,
            Self::Wide(_) => Encoding::Ucs2,
        }
    }

    /// Length in code units (bytes for Latin1/Utf8, u16s for Ucs2/Utf16, u32s for Ucs4).
    #[inline]
    pub const fn len(self) -> usize {
        match self {
            Self::Latin1(b) => b.len(),
            Self::Utf8(s) => s.len(),
            Self::Ucs2(u) | Self::Utf16(u) => u.len(),
            Self::Ucs4(u) => u.len(),
            Self::Wide(w) => w.len,
        }
    }

    /// Whether the input has length zero.
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.len() == 0
    }

    /// Raw pointer to the start of the underlying storage (passed to JIT code).
    #[inline]
    pub const fn as_ptr(self) -> *const u8 {
        match self {
            Self::Latin1(b) => b.as_ptr(),
            Self::Utf8(s) => s.as_ptr(),
            Self::Ucs2(u) | Self::Utf16(u) => u.as_ptr().cast::<u8>(),
            Self::Ucs4(u) => u.as_ptr().cast::<u8>(),
            Self::Wide(w) => w.points.as_ptr().cast::<u8>(),
        }
    }

    /// Returns the underlying byte slice when this is a 1-byte encoding.
    #[inline]
    pub const fn as_bytes(self) -> Option<&'a [u8]> {
        match self {
            Self::Latin1(b) => Some(b),
            Self::Utf8(s) => Some(s.as_bytes()),
            Self::Ucs2(_) | Self::Utf16(_) | Self::Ucs4(_) | Self::Wide(_) => None,
        }
    }

    /// Returns the underlying `u16` slice when this is a 2-byte encoding.
    #[inline]
    pub const fn as_u16(self) -> Option<&'a [u16]> {
        match self {
            Self::Ucs2(u) | Self::Utf16(u) => Some(u),
            _ => None,
        }
    }

    /// Returns the underlying `u32` slice when this is a 4-byte encoding.
    #[inline]
    pub const fn as_u32(self) -> Option<&'a [u32]> {
        match self {
            Self::Ucs4(u) => Some(u),
            _ => None,
        }
    }

    /// Returns `true` if the UTF-8 string is pure ASCII (allowing 1-byte Latin1 fast paths).
    #[inline]
    pub const fn is_ascii_bytes(self) -> bool {
        match self {
            Self::Latin1(b) => b.is_ascii(),
            Self::Utf8(s) => s.is_ascii(),
            _ => false,
        }
    }

    /// Decodes the next code point at unit offset `pos` (strictly below `limit`), returning
    /// `(code_point, next_pos)`.
    #[inline]
    pub fn decode_forward(self, pos: usize, limit: usize) -> Option<(u32, usize)> {
        if pos >= limit {
            return None;
        }
        match self {
            Self::Latin1(b) => Some((u32::from(b[pos]), pos + 1)),
            Self::Utf8(s) => {
                let bytes = s.as_bytes();
                let b0 = bytes[pos];
                if b0 < 0x80 {
                    return Some((u32::from(b0), pos + 1));
                }
                let ch = s[pos..limit].chars().next()?;
                Some((u32::from(ch), pos + ch.len_utf8()))
            }
            Self::Ucs2(u) => Some((u32::from(u[pos]), pos + 1)),
            Self::Utf16(u) => {
                let unit = u32::from(u[pos]);
                if (0xD800..0xDC00).contains(&unit) && pos + 1 < limit {
                    let low = u32::from(u[pos + 1]);
                    if (0xDC00..0xE000).contains(&low) {
                        let cp = 0x1_0000 + ((unit - 0xD800) << 10) + (low - 0xDC00);
                        return Some((cp, pos + 2));
                    }
                }
                Some((unit, pos + 1))
            }
            Self::Ucs4(u) => Some((u[pos], pos + 1)),
            Self::Wide(w) => Some(w.decode_forward(pos, limit)),
        }
    }

    /// Decodes the code point immediately preceding `pos` (at or above `floor`), returning
    /// `(code_point, prev_pos)`.
    #[inline]
    pub fn decode_backward(self, pos: usize, floor: usize) -> Option<(u32, usize)> {
        if pos <= floor {
            return None;
        }
        match self {
            Self::Latin1(b) => Some((u32::from(b[pos - 1]), pos - 1)),
            Self::Utf8(s) => {
                let bytes = s.as_bytes();
                let b = bytes[pos - 1];
                if b < 0x80 {
                    return Some((u32::from(b), pos - 1));
                }
                let ch = s[floor..pos].chars().next_back()?;
                Some((u32::from(ch), pos - ch.len_utf8()))
            }
            Self::Ucs2(u) => Some((u32::from(u[pos - 1]), pos - 1)),
            Self::Utf16(u) => {
                let unit = u32::from(u[pos - 1]);
                if (0xDC00..0xE000).contains(&unit) && pos >= floor + 2 {
                    let high = u32::from(u[pos - 2]);
                    if (0xD800..0xDC00).contains(&high) {
                        let cp = 0x1_0000 + ((high - 0xD800) << 10) + (unit - 0xDC00);
                        return Some((cp, pos - 2));
                    }
                }
                Some((unit, pos - 1))
            }
            Self::Ucs4(u) => Some((u[pos - 1], pos - 1)),
            Self::Wide(w) => Some(w.decode_backward(pos, floor)),
        }
    }

    /// Advances `pos` by one character (for unanchored search progression).
    #[inline]
    pub fn advance_one(self, pos: usize, limit: usize) -> usize {
        if pos >= limit {
            return pos + 1;
        }
        match self {
            Self::Latin1(_) | Self::Ucs2(_) | Self::Ucs4(_) => pos + 1,
            Self::Utf8(s) => {
                let b0 = s.as_bytes()[pos];
                if b0 < 0x80 {
                    pos + 1
                } else {
                    s[pos..limit]
                        .chars()
                        .next()
                        .map_or(pos + 1, |c| pos + c.len_utf8())
                }
            }
            Self::Utf16(u) => {
                if (0xD800..0xDC00).contains(&u[pos])
                    && pos + 1 < limit
                    && (0xDC00..0xE000).contains(&u[pos + 1])
                {
                    pos + 2
                } else {
                    pos + 1
                }
            }
            Self::Wide(w) => {
                if w.pairs && is_high(w.unit(pos)) && pos + 1 < limit && is_low(w.unit(pos + 1)) {
                    pos + 2
                } else {
                    pos + 1
                }
            }
        }
    }

    /// Returns a single raw code unit at `pos` (panics if out of bounds).
    #[inline]
    pub fn raw_unit(self, pos: usize) -> u32 {
        match self {
            Self::Latin1(b) => u32::from(b[pos]),
            Self::Utf8(s) => u32::from(s.as_bytes()[pos]),
            Self::Ucs2(u) | Self::Utf16(u) => u32::from(u[pos]),
            Self::Ucs4(u) => u[pos],
            Self::Wide(w) => w.unit(pos),
        }
    }

    /// Whether surrogate pairs decode as one character: JS `u`/`v` mode over UTF-16 units.
    #[inline]
    pub const fn pairs(self) -> bool {
        match self {
            Self::Utf16(_) => true,
            Self::Wide(w) => w.pairs,
            _ => false,
        }
    }
}
