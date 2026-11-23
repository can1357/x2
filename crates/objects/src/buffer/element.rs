//! Native single-element struct formats used by memoryview indexing and assignment.

use core::ptr;

use abi::Value;
use num_bigint::Sign;

use crate::{Exc, PyResult, Raised, Rt, TypeFlags, bytes, complex, int, number};

#[derive(Clone, Copy)]
enum Kind {
    Signed,
    Unsigned,
    Pointer,
    Bool,
    Char,
    Half,
    Float,
    Double,
    /// `Zf`: two `float`s, real then imaginary.
    ComplexFloat,
    /// `Zd`: two `double`s, real then imaginary.
    ComplexDouble,
}

#[derive(Clone, Copy)]
pub(super) struct Format {
    code: u8,
    kind: Kind,
    size: usize,
}

impl Format {
    pub(super) fn parse(text: &str) -> Option<Self> {
        let text = text.strip_prefix('@').unwrap_or(text).as_bytes();
        match text {
            [code] => Self::from_code(*code),
            // The complex formats keep the code of their part (`f`, `d`) behind a `Z`.
            b"Zf" => Some(Self {
                code: b'f',
                kind: Kind::ComplexFloat,
                size: 8,
            }),
            b"Zd" => Some(Self {
                code: b'd',
                kind: Kind::ComplexDouble,
                size: 16,
            }),
            _ => None,
        }
    }

    pub(super) const fn from_code(code: u8) -> Option<Self> {
        let long = if cfg!(target_os = "windows") {
            4
        } else {
            size_of::<isize>()
        };
        let (kind, size) = match code {
            b'b' => (Kind::Signed, 1),
            b'B' => (Kind::Unsigned, 1),
            b'h' => (Kind::Signed, 2),
            b'H' => (Kind::Unsigned, 2),
            b'i' => (Kind::Signed, 4),
            b'I' => (Kind::Unsigned, 4),
            b'l' => (Kind::Signed, long),
            b'L' => (Kind::Unsigned, long),
            b'q' => (Kind::Signed, 8),
            b'Q' => (Kind::Unsigned, 8),
            b'n' => (Kind::Signed, size_of::<isize>()),
            b'N' => (Kind::Unsigned, size_of::<usize>()),
            b'P' => (Kind::Pointer, size_of::<usize>()),
            b'?' => (Kind::Bool, 1),
            b'c' => (Kind::Char, 1),
            b'e' => (Kind::Half, 2),
            b'f' => (Kind::Float, 4),
            b'd' => (Kind::Double, 8),
            _ => return None,
        };
        Some(Self { code, kind, size })
    }
    pub(super) const fn size(self) -> usize {
        self.size
    }
    pub(super) const fn byte(self) -> bool {
        matches!(self.code, b'b' | b'B' | b'c')
            && !matches!(self.kind, Kind::ComplexFloat | Kind::ComplexDouble)
    }

    /// The format as CPython's messages name it (`'B'`, `'Zd'`).
    fn name(self) -> String {
        let code = char::from(self.code);
        match self.kind {
            Kind::ComplexFloat | Kind::ComplexDouble => format!("Z{code}"),
            _ => code.to_string(),
        }
    }
}

pub(super) fn supported(rt: &mut Rt, text: &str) -> PyResult<Format> {
    Format::parse(text).ok_or_else(|| {
        rt.raise(
            Exc::NotImplementedError,
            format!("memoryview: unsupported format {text}"),
        )
    })
}

fn word(data: *const u8, size: usize) -> u64 {
    // SAFETY: callers supply one initialized native-format element. A sliced or cast
    // view need not be aligned, so these are deliberately unaligned native-endian loads.
    unsafe {
        match size {
            1 => u64::from(data.read()),
            2 => u64::from(data.cast::<u16>().read_unaligned()),
            4 => u64::from(data.cast::<u32>().read_unaligned()),
            8 => data.cast::<u64>().read_unaligned(),
            _ => unreachable!("native scalar word width"),
        }
    }
}

/// Reads one initialized element; the caller roots and pins the underlying exporter.
pub(super) unsafe fn unpack(rt: &mut Rt, format: Format, data: *const u8) -> PyResult<Value> {
    match format.kind {
        Kind::Signed => {
            let shift = 64 - format.size * 8;
            int::from_i64(rt, ((word(data, format.size) << shift) as i64) >> shift)
        }
        Kind::Unsigned | Kind::Pointer => int::from_i128(rt, i128::from(word(data, format.size))),
        Kind::Bool => {
            // SAFETY: the caller provides at least one initialized byte.
            Ok(Value::from_bool(unsafe { data.read() } != 0))
        }
        Kind::Char => {
            // SAFETY: the caller provides at least one initialized byte.
            bytes::from_bytes(rt, &[unsafe { data.read() }])
        }
        Kind::Half => Ok(Value::from_f64(from_half(word(data, 2) as u16))),
        Kind::Float => {
            // SAFETY: unaligned reads are allowed; all f32 bit patterns are valid.
            Ok(Value::from_f64(f64::from(unsafe {
                ptr::read_unaligned(data.cast::<f32>())
            })))
        }
        Kind::Double => {
            // SAFETY: unaligned reads are allowed; all f64 bit patterns are valid.
            Ok(Value::from_f64(unsafe {
                ptr::read_unaligned(data.cast::<f64>())
            }))
        }
        Kind::ComplexFloat => {
            // SAFETY: the element holds two unaligned f32s; all bit patterns are valid.
            let (real, imag) = unsafe {
                (
                    ptr::read_unaligned(data.cast::<f32>()),
                    ptr::read_unaligned(data.add(4).cast::<f32>()),
                )
            };
            complex::new(rt, f64::from(real), f64::from(imag))
        }
        Kind::ComplexDouble => {
            // SAFETY: the element holds two unaligned f64s; all bit patterns are valid.
            let (real, imag) = unsafe {
                (
                    ptr::read_unaligned(data.cast::<f64>()),
                    ptr::read_unaligned(data.add(8).cast::<f64>()),
                )
            };
            complex::new(rt, real, imag)
        }
    }
}

fn invalid(rt: &mut Rt, format: Format, exception: Exc) -> Raised {
    let kind = if exception == Exc::TypeError {
        "type"
    } else {
        "value"
    };
    rt.raise(
        exception,
        format!("memoryview: invalid {kind} for format '{}'", format.name()),
    )
}

fn conversion<T>(rt: &mut Rt, format: Format, result: PyResult<T>) -> PyResult<T> {
    result.map_err(|_| {
        let kind = if rt.pending_matches(Exc::TypeError) {
            Exc::TypeError
        } else {
            Exc::ValueError
        };
        rt.clear_exception();
        invalid(rt, format, kind)
    })
}

fn unsigned(value: Value) -> Option<u64> {
    if value.is_int_or_bool() {
        return u64::try_from(value.as_int()).ok();
    }
    int::with_big(value, |value| {
        if value.sign() == Sign::Minus {
            return None;
        }
        let mut digits = value.iter_u64_digits();
        let result = digits.next().unwrap_or(0);
        if digits.next().is_some() {
            None
        } else {
            Some(result)
        }
    })
}

/// Converts completely before any target-buffer write, including callbacks and errors.
pub(super) fn pack(rt: &mut Rt, format: Format, value: Value) -> PyResult<[u8; 16]> {
    let mut result = [0; 16];
    let bits = match format.kind {
        Kind::ComplexFloat | Kind::ComplexDouble => {
            // `PyComplex_AsCComplex`; its errors become CPython's format errors.
            let converted = complex::as_c_complex(rt, value);
            let (real, imag) = conversion(rt, format, converted)?;
            if matches!(format.kind, Kind::ComplexFloat) {
                result[..4].copy_from_slice(&(real as f32).to_ne_bytes());
                result[4..8].copy_from_slice(&(imag as f32).to_ne_bytes());
            } else {
                result[..8].copy_from_slice(&real.to_ne_bytes());
                result[8..].copy_from_slice(&imag.to_ne_bytes());
            }
            return Ok(result);
        }
        Kind::Char => {
            if !rt.has_type_flags(value, TypeFlags::BYTES_SUBCLASS) {
                return Err(invalid(rt, format, Exc::TypeError));
            }
            let data = bytes::as_vec(value).expect("bytes storage");
            if data.len() != 1 {
                return Err(invalid(rt, format, Exc::ValueError));
            }
            result[0] = data[0];
            return Ok(result);
        }
        Kind::Bool => {
            let converted = number::truthy(rt, value);
            result[0] = u8::from(conversion(rt, format, converted)?);
            return Ok(result);
        }
        Kind::Float | Kind::Double | Kind::Half => {
            let converted = number::as_f64(rt, value);
            let value = conversion(rt, format, converted)?;
            match format.kind {
                Kind::Double => value.to_bits(),
                Kind::Float => u64::from((value as f32).to_bits()),
                Kind::Half => {
                    u64::from(to_half(value).ok_or_else(|| invalid(rt, format, Exc::ValueError))?)
                }
                _ => unreachable!("floating formats"),
            }
        }
        Kind::Pointer => {
            if !rt.has_type_flags(value, TypeFlags::INT_SUBCLASS) {
                return Err(invalid(rt, format, Exc::TypeError));
            }
            if int::is_negative(value) {
                int::to_i64(value).map(|v| v as u64)
            } else {
                unsigned(value)
            }
            .ok_or_else(|| invalid(rt, format, Exc::ValueError))?
        }
        Kind::Signed | Kind::Unsigned => {
            let converted = number::index(rt, value);
            let integer = conversion(rt, format, converted)?;

            if matches!(format.kind, Kind::Signed) {
                let signed =
                    int::to_i64(integer).ok_or_else(|| invalid(rt, format, Exc::ValueError))?;
                let shift = 64 - format.size * 8;
                if (signed << shift) >> shift != signed {
                    return Err(invalid(rt, format, Exc::ValueError));
                }
                signed as u64
            } else {
                let unsigned =
                    unsigned(integer).ok_or_else(|| invalid(rt, format, Exc::ValueError))?;
                if format.size < 8 && unsigned >= 1_u64 << (format.size * 8) {
                    return Err(invalid(rt, format, Exc::ValueError));
                }
                unsigned
            }
        }
    };
    for (index, byte) in result.iter_mut().enumerate().take(format.size) {
        let shift = if cfg!(target_endian = "little") {
            index
        } else {
            format.size - index - 1
        } * 8;
        *byte = (bits >> shift) as u8;
    }
    Ok(result)
}

pub(super) fn from_half(bits: u16) -> f64 {
    let sign = if bits & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exponent = (bits >> 10) & 31;
    let fraction = bits & 1023;
    match exponent {
        0 => sign * f64::from(fraction) * 2.0_f64.powi(-24),
        31 if fraction == 0 => sign * f64::INFINITY,
        31 => f64::NAN.copysign(sign),
        _ => sign * f64::from(1024 + fraction) * 2.0_f64.powi(i32::from(exponent) - 25),
    }
}

pub(super) fn to_half(value: f64) -> Option<u16> {
    let bits = value.to_bits();
    let sign = ((bits >> 48) as u16) & 0x8000;
    let exponent = ((bits >> 52) & 0x7ff) as i32 - 1023;
    if value.is_nan() {
        return Some(sign | 0x7e00);
    }
    if value.is_infinite() {
        return Some(sign | 0x7c00);
    }
    if exponent < -25 {
        return Some(sign);
    }
    if exponent > 15 {
        return None;
    }
    let significand = (bits & ((1_u64 << 52) - 1)) | 1_u64 << 52;
    let shift = 42 + (-14 - exponent).max(0) as u32;
    let mut rounded = significand >> shift;
    let remainder = significand & ((1_u64 << shift) - 1);
    let halfway = 1_u64 << (shift - 1);
    if remainder > halfway || (remainder == halfway && rounded & 1 != 0) {
        rounded += 1;
    }
    if exponent < -14 {
        return Some(sign | rounded as u16);
    }
    let mut exponent = exponent + 15;
    if rounded == 2048 {
        rounded >>= 1;
        exponent += 1;
    }
    if exponent >= 31 {
        return None;
    }
    Some(sign | ((exponent as u16) << 10) | ((rounded as u16) & 1023))
}
