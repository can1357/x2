//! Direct writes for the trace recorder's plain numeric template fields.

use abi::{RootRange, Value};
use core::{mem::MaybeUninit, slice};

use super::{
    Str, code_points, copy_bytes, copy_into, decimal_count, fresh_value, from_code_points,
    from_i64, is_high_surrogate, is_low_surrogate, joins_surrogates, len, maximum_for,
    unfilled_allocation, write_ascii, write_decimal,
};
use crate::{Gc, Rt, error::PyResult};

/// The two-bit kind of a template operand, recorded once by the tracing JIT.
#[derive(Clone, Copy)]
#[repr(u8)]
pub enum PartKind {
    /// A live exact string (literal or dynamic).
    Text = 1,
    /// An exact immediate integer Number.
    Integer = 2,
    /// A binary64 Number, including both signs of zero and non-finite values.
    Double = 3,
}

/// A sized operand. Decimal integers need no scratch storage.
#[derive(Clone, Copy)]
enum Piece<'a> {
    Text(Gc<Str>, usize),
    Int(i64, usize),
    Double(&'a [u8]),
}

impl Piece<'_> {
    #[inline(always)]
    const fn len(self) -> usize {
        match self {
            Self::Text(_, n) | Self::Int(_, n) => n,
            Self::Double(bytes) => bytes.len(),
        }
    }

    #[inline(always)]
    fn copy_wide(self, out: Gc<Str>, at: usize) {
        match self {
            Self::Text(text, _) => copy_into(out, at, text),
            Self::Int(n, _) => write_ascii(out, at, crate::int::decimal_ascii(n, &mut [0; 20])),
            Self::Double(bytes) => write_ascii(out, at, bytes),
        }
    }
}

/// Join the trace's typed plain operands into one JS string; layout zero ends the inputs.
#[inline]
pub fn join(
    rt: &mut Rt,
    mut layout: u8,
    fields: &[Value; 4],
    number_text: impl for<'a> Fn(f64, &'a mut [u8; 64]) -> &'a str,
) -> PyResult<Value> {
    let mut scratch = [MaybeUninit::<[u8; 64]>::uninit(); 4];
    let mut pieces = [MaybeUninit::<Piece<'_>>::uninit(); 4];
    let mut count = 0;
    let mut length = 0_usize;
    let mut maximum = 127;
    let mut last_text = None;
    let mut seam = false;
    for (&field, scratch) in fields.iter().zip(&mut scratch) {
        let kind = layout & 3;
        layout >>= 2;
        let piece = match kind {
            0 => break,
            1 => {
                let text = Gc::<Str>::exact(field).expect("trace template string");
                let n = len(text);
                if n == 0 {
                    continue;
                }
                let bound = maximum_for(text);
                maximum = maximum.max(bound);
                if bound > 255 {
                    seam |= last_text.is_some_and(|last| joins_surrogates(last, text));
                    last_text = Some(text);
                } else {
                    last_text = None;
                }
                Piece::Text(text, n)
            }
            2 => {
                let n = field.as_int();
                Piece::Int(n, decimal_count(n.unsigned_abs()) + usize::from(n < 0))
            }
            _ => Piece::Double(number_text(field.as_f64(), scratch.write([0; 64])).as_bytes()),
        };
        if !matches!(piece, Piece::Text(..)) {
            last_text = None;
        }
        length = length.saturating_add(piece.len());
        pieces[count].write(piece);
        count += 1;
    }
    // SAFETY: exactly the first `count` slots were written by the sizing loop.
    let pieces = unsafe { slice::from_raw_parts(pieces.as_ptr().cast::<Piece<'_>>(), count) };
    if let [Piece::Int(n, _)] = *pieces {
        return from_i64(rt, n);
    }
    if length > isize::MAX as usize {
        return Err(rt.raise(crate::Exc::OverflowError, "template result is too long"));
    }
    if seam {
        return join_surrogates(rt, pieces, length);
    }
    let mut roots = RootRange::new(fields.as_ptr(), fields.len());
    // SAFETY: the trace arguments and range node stay in place through allocation. No
    // operation after unlinking can collect until all parts have been read.
    unsafe { rt.th.link_roots(&raw mut roots) };
    let output = unfilled_allocation(rt, length, maximum);
    // SAFETY: linked above; unlink before propagating an allocation failure.
    unsafe { rt.th.unlink_roots(&raw mut roots) };
    let output = output?;
    if maximum <= 255 {
        let mut dst = output.tail().cast_mut();
        for &piece in pieces {
            let count = piece.len();
            // SAFETY: the result has exactly `length` writable width-one units. Every
            // nonoverlapping piece owns its next `count` units; digits have that length.
            unsafe {
                match piece {
                    Piece::Text(text, _) => copy_bytes(text.payload(), dst, count),
                    Piece::Int(n, _) => write_decimal(dst, count, n.unsigned_abs(), n < 0),
                    Piece::Double(bytes) => copy_bytes(bytes.as_ptr(), dst, count),
                }
                dst = dst.add(count);
            }
        }
    } else {
        let mut at = 0;
        for &piece in pieces {
            piece.copy_wide(output, at);
            at += piece.len();
        }
    }
    Ok(fresh_value(output))
}

/// Match JS's UTF-16 seam reconstruction when two text pieces form a surrogate pair.
#[cold]
fn join_surrogates(rt: &mut Rt, pieces: &[Piece<'_>], length: usize) -> PyResult<Value> {
    let mut points = Vec::<u32>::with_capacity(length);
    for &piece in pieces {
        match piece {
            Piece::Text(text, _) => {
                for point in code_points(text) {
                    if is_low_surrogate(point)
                        && let Some(last) = points.last_mut().filter(|last| is_high_surrogate(**last))
                    {
                        *last = 0x10000 + ((*last - 0xd800) << 10) + (point - 0xdc00);
                    } else {
                        points.push(point);
                    }
                }
            }
            Piece::Int(n, _) => points.extend(crate::int::decimal_ascii(n, &mut [0; 20]).iter().copied().map(u32::from)),
            Piece::Double(bytes) => points.extend(bytes.iter().copied().map(u32::from)),
        }
    }
    from_code_points(rt, &points)
}
