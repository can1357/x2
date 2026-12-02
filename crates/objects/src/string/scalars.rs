//! Stored code points read as Unicode scalars, the way JavaScript's UTF-16 view and the
//! WHATWG UTF-8 encoder read them: two stored surrogate halves next to each other (a Python
//! string can hold them) are one scalar, and a lone surrogate is U+FFFD. Each operation is
//! one width-specialized pass over the stored units; finding the surrogates tests whole
//! blocks without a branch per unit, so text without them costs one vectorized scan.

use std::collections::TryReserveError;

use abi::Value;

use super::{Gc, PyResult, Rt, Str, combine_surrogates, from_code_points, high_units};

/// Units tested at once by [`first_surrogate`].
const BLOCK: usize = 32;

/// Whether the stored code point `unit` is a surrogate.
#[inline(always)]
const fn is_surrogate(unit: u32) -> bool {
    unit.wrapping_sub(0xD800) < 0x800
}

/// The index of the first surrogate among `units`.
#[inline]
fn first_surrogate<U: Copy + Into<u32>>(units: &[U]) -> Option<usize> {
    let find = |run: &[U]| run.iter().position(|&unit| is_surrogate(unit.into()));
    let (blocks, rest) = units.as_chunks::<BLOCK>();
    for (index, block) in blocks.iter().enumerate() {
        if block.iter().fold(false, |any, &unit| any | is_surrogate(unit.into())) {
            return find(block).map(|at| index * BLOCK + at);
        }
    }
    find(rest).map(|at| blocks.len() * BLOCK + at)
}

/// Whether the surrogate at `units[index]` is a high one followed by a low one.
#[inline]
fn pair_at<U: Copy + Into<u32>>(units: &[U], index: usize) -> bool {
    (0xD800..0xDC00).contains(&units[index].into())
        && units
            .get(index + 1)
            .is_some_and(|&low| (0xDC00..0xE000).contains(&low.into()))
}

/// The index of the first lone surrogate among `units`.
fn first_lone<U: Copy + Into<u32>>(units: &[U]) -> Option<usize> {
    let mut from = 0;
    while let Some(found) = first_surrogate(&units[from..]) {
        let index = from + found;
        if !pair_at(units, index) {
            return Some(index);
        }
        from = index + 2;
    }
    None
}

/// The stored surrogate pairs among `units`.
fn stored_pairs<U: Copy + Into<u32>>(units: &[U]) -> usize {
    let (mut pairs, mut from) = (0, 0);
    while let Some(found) = first_surrogate(&units[from..]) {
        let index = from + found;
        if pair_at(units, index) {
            pairs += 1;
            from = index + 2;
        } else {
            from = index + 1;
        }
    }
    pairs
}

/// The code-point index of the first lone surrogate of `text` in its UTF-16 form.
///
/// A lone surrogate is a high one not followed by a low one, or a low one not after a high
/// one; `None` when the text is well formed (`String.prototype.isWellFormed`).
pub fn lone_surrogate(text: Gc<Str>) -> Option<usize> {
    if let Some(units) = text.ucs2() {
        first_lone(units)
    } else {
        text.ucs4().and_then(first_lone)
    }
}

/// `text` with every lone surrogate replaced by U+FFFD (`String.prototype.toWellFormed`):
/// `text` itself when it has none.
///
/// # Errors
/// Allocation failure.
pub fn to_well_formed(rt: &mut Rt, text: Gc<Str>) -> PyResult<Value> {
    fn replaced<U: Copy + Into<u32>>(rt: &mut Rt, units: &[U]) -> PyResult<Value> {
        let mut points = Vec::with_capacity(units.len());
        let mut index = 0;
        while let Some(&unit) = units.get(index) {
            let unit = unit.into();
            points.push(if !is_surrogate(unit) {
                unit
            } else if pair_at(units, index) {
                index += 1;
                combine_surrogates(unit, units[index].into())
            } else {
                0xFFFD
            });
            index += 1;
        }
        from_code_points(rt, &points)
    }
    if let Some(units) = text.ucs2() {
        if first_lone(units).is_some() {
            return replaced(rt, units);
        }
    } else if let Some(units) = text.ucs4()
        && first_lone(units).is_some()
    {
        return replaced(rt, units);
    }
    Ok(text.value(rt))
}

/// The UTF-8 size of `units` with every surrogate counted as three bytes, and whether
/// there is one.
#[inline]
pub(super) fn wide_extent<U: Copy + Into<u32>>(units: &[U]) -> (usize, bool) {
    let (mut size, mut surrogate) = (units.len(), false);
    for &unit in units {
        let unit = unit.into();
        size += usize::from(unit >= 0x80) + usize::from(unit >= 0x800) + usize::from(unit >= 0x1_0000);
        surrogate |= is_surrogate(unit);
    }
    (size, surrogate)
}

/// The UTF-8 size of wide `units` as [`utf8_lossy_into`] encodes them.
fn wide_utf8_length<U: Copy + Into<u32>>(units: &[U]) -> usize {
    let (size, surrogate) = wide_extent(units);
    // A stored pair is one four-byte scalar, not two three-byte replacements.
    if surrogate { size - 2 * stored_pairs(units) } else { size }
}

/// Counts UTF-8 bytes for BMP storage and pairs adjacent stored surrogate halves, including
/// those on a vector boundary.
fn utf8_ucs2_length(units: &[u16]) -> usize {
    use core::simd::{Select, Simd, cmp::SimdPartialOrd, num::SimdUint};
    let (blocks, tail) = units.as_chunks::<16>();
    if blocks.is_empty() {
        return wide_utf8_length(units);
    }
    let one = Simd::splat(1u16);
    let zero = Simd::splat(0u16);
    let mut size = units.len();
    let mut previous_high = false;
    for block in blocks {
        let units = Simd::from_array(*block);
        let non_ascii = units.simd_ge(Simd::splat(0x80));
        let three_bytes = units.simd_ge(Simd::splat(0x800));
        size += usize::from((non_ascii.select(one, zero) + three_bytes.select(one, zero)).reduce_sum());
        let surrogate = units.simd_ge(Simd::splat(0xd800)) & units.simd_lt(Simd::splat(0xe000));
        if surrogate.any() {
            let high = (surrogate & units.simd_lt(Simd::splat(0xdc00))).to_bitmask();
            let low = (surrogate & units.simd_ge(Simd::splat(0xdc00))).to_bitmask();
            size -= 2 * ((((high << 1) | u64::from(previous_high)) & low).count_ones() as usize);
            previous_high = high & (1 << 15) != 0;
        } else {
            previous_high = false;
        }
    }
    for &unit in tail {
        size += usize::from(unit >= 0x80) + usize::from(unit >= 0x800);
        if previous_high && (0xdc00..0xe000).contains(&unit) {
            size -= 2;
        }
        previous_high = (0xd800..0xdc00).contains(&unit);
    }
    size
}

/// The length of the WHATWG UTF-8 encoding of `text` (`Buffer.byteLength`): a lone
/// surrogate counts as the three bytes of U+FFFD.
#[inline]
pub fn utf8_length(text: Gc<Str>) -> usize {
    if super::is_ascii(text) {
        super::len(text)
    } else if let Some(units) = text.narrow() {
        units.len() + high_units(units)
    } else if let Some(units) = text.ucs2() {
        utf8_ucs2_length(units)
    } else {
        text.ucs4().map_or(0, wide_utf8_length)
    }
}

/// Writes the UTF-8 encoding of the scalar `c` (U+0080 or above) at `out`; returns its size.
///
/// # Safety
/// `out` is valid for four byte writes.
#[inline(always)]
pub const unsafe fn put_scalar(c: u32, out: *mut u8) -> usize {
    // SAFETY: the caller provides four writable bytes; at most that many are written.
    unsafe {
        if c < 0x800 {
            out.write(0xC0 | (c >> 6) as u8);
            out.add(1).write(0x80 | (c & 63) as u8);
            2
        } else if c < 0x1_0000 {
            out.write(0xE0 | (c >> 12) as u8);
            out.add(1).write(0x80 | ((c >> 6) & 63) as u8);
            out.add(2).write(0x80 | (c & 63) as u8);
            3
        } else {
            out.write(0xF0 | (c >> 18) as u8);
            out.add(1).write(0x80 | ((c >> 12) & 63) as u8);
            out.add(2).write(0x80 | ((c >> 6) & 63) as u8);
            out.add(3).write(0x80 | (c & 63) as u8);
            4
        }
    }
}

/// Writes the UTF-8 encoding of wide `units` at `out` (stored pairs joined, lone surrogates
/// U+FFFD); returns the bytes written. Runs of four ASCII units are stored as one word.
///
/// # Safety
/// `out` is valid for [`wide_utf8_length`] byte writes.
pub(super) unsafe fn write_wide_utf8<U: Copy + Into<u32>>(units: &[U], out: *mut u8) -> usize {
    let (mut index, mut written) = (0, 0);
    // SAFETY: every unit writes no more bytes than `wide_utf8_length` counts for it.
    unsafe {
        while index < units.len() {
            if let Some(&[a, b, c, d]) = units.get(index..index + 4) {
                let quad = [a.into(), b.into(), c.into(), d.into()];
                if quad[0] | quad[1] | quad[2] | quad[3] < 0x80 {
                    out.add(written).cast::<[u8; 4]>().write_unaligned(quad.map(|unit| unit as u8));
                    index += 4;
                    written += 4;
                    continue;
                }
            }
            let mut c = units[index].into();
            if c < 0x80 {
                out.add(written).write(c as u8);
                written += 1;
                index += 1;
                continue;
            }
            if is_surrogate(c) {
                c = if pair_at(units, index) {
                    index += 1;
                    combine_surrogates(c, units[index].into())
                } else {
                    0xFFFD
                };
            }
            written += put_scalar(c, out.add(written));
            index += 1;
        }
    }
    written
}

/// Appends the WHATWG UTF-8 encoding of `text` to `output` (`TextEncoder.encode`), sized
/// exactly up front: stored surrogate pairs are one scalar, lone surrogates U+FFFD.
///
/// # Errors
/// `output` cannot grow.
pub fn utf8_lossy_into(text: Gc<Str>, output: &mut Vec<u8>) -> Result<(), TryReserveError> {
    if text.width() == 1 {
        return super::utf8_into(text, output).expect("Latin-1 text holds no surrogate");
    }
    let size = utf8_length(text);
    output.try_reserve(size)?;
    let start = output.len();
    // SAFETY: `size` bytes are reserved after `start`, and the encoder writes exactly
    // `utf8_length(text)` of them before `set_len`.
    unsafe {
        let out = output.as_mut_ptr().add(start);
        let written = match text.ucs2() {
            Some(units) => write_wide_utf8(units, out),
            None => write_wide_utf8(text.ucs4().expect("width-4 units"), out),
        };
        debug_assert_eq!(written, size);
        output.set_len(start + size);
    }
    Ok(())
}
