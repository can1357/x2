//! Input abstraction over 1-byte (UTF-8 / Latin-1 / raw bytes), 2-byte (UCS-2 / UTF-16),
//! and 4-byte (UCS-4) subjects, plus UTF-16 surrogate-pair decoding for JS Unicode mode.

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
        }
    }

    /// Returns the underlying byte slice when this is a 1-byte encoding.
    #[inline]
    pub const fn as_bytes(self) -> Option<&'a [u8]> {
        match self {
            Self::Latin1(b) => Some(b),
            Self::Utf8(s) => Some(s.as_bytes()),
            Self::Ucs2(_) | Self::Utf16(_) | Self::Ucs4(_) => None,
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
        }
    }
}
