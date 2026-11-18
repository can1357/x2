//! Struct conversions and byte order; native decoding and half conversion are shared.

use abi::Value;
use objects::{
    Exc, PyResult, Rt, Slot, TypeFlags, buffer, bytes, call, complex, int, number, tuple,
};

use super::format::{ByteOrder, Compiled, Field};

#[derive(Clone, Copy)]
enum Signedness {
    Signed,
    Unsigned,
}

#[derive(Clone, Copy)]
enum FloatOverflow {
    Checked,
    Native,
}

fn index(rt: &mut Rt, value: Value) -> PyResult<Value> {
    // Immediate ints and bools are read as their value by every caller.
    if value.is_int_or_bool() {
        return Ok(value);
    }
    if !rt.has_type_flags(value, TypeFlags::INT_SUBCLASS)
        && rt.type_of(value).slot(Slot::Index).is_none()
    {
        return Err(super::error(rt, "required argument is not an integer"));
    }
    number::index(rt, value)
}

fn magnitude(value: Value) -> Option<u64> {
    if value.is_int_or_bool() {
        return Some(value.as_int().unsigned_abs());
    }
    int::with_big(value, |integer| {
        let mut digits = integer.iter_u64_digits();
        let magnitude = digits.next().unwrap_or(0);
        if digits.next().is_none() {
            Some(magnitude)
        } else {
            None
        }
    })
}

fn range(rt: &mut Rt, field: &Field, signedness: Signedness) -> objects::Raised {
    let unsigned = matches!(signedness, Signedness::Unsigned);
    let bits = field.size * 8;
    let maximum = (1_u128 << bits) - 1;
    if unsigned {
        super::error(
            rt,
            format!(
                "'{}' format requires 0 <= number <= {maximum}",
                char::from(field.code)
            ),
        )
    } else {
        let maximum = (maximum >> 1) as i128;
        super::error(
            rt,
            format!(
                "'{}' format requires {} <= number <= {maximum}",
                char::from(field.code),
                -maximum - 1
            ),
        )
    }
}

fn real(rt: &mut Rt, value: Value) -> PyResult<f64> {
    number::as_f64(rt, value).map_err(|_| {
        rt.clear_exception();
        super::error(rt, "required argument is not a float")
    })
}

fn complex_parts(rt: &mut Rt, value: Value) -> PyResult<(f64, f64)> {
    let converted = (|| {
        if let Some(parts) = complex::parts(rt, value) {
            return Ok(parts);
        }
        if let Some(value) = call::call_slot(rt, Slot::Complex, value, &[])? {
            return complex::parts(rt, value)
                .ok_or_else(|| rt.raise(Exc::TypeError, "__complex__ returned non-complex"));
        }
        number::as_f64(rt, value).map(|value| (value, 0.0))
    })();
    converted.map_err(|_| {
        rt.clear_exception();
        super::error(rt, "required argument is not a complex")
    })
}

fn float_bits(rt: &mut Rt, value: f64, code: u8, overflow: FloatOverflow) -> PyResult<u64> {
    match code {
        b'e' => buffer::f64_to_half(value)
            .map(u64::from)
            .ok_or_else(|| rt.raise(Exc::OverflowError, "float too large to pack with e format")),
        b'f' => {
            let narrowed = value as f32;
            if matches!(overflow, FloatOverflow::Checked)
                && value.is_finite()
                && narrowed.is_infinite()
            {
                return Err(rt.raise(Exc::OverflowError, "float too large to pack with f format"));
            }
            Ok(u64::from(narrowed.to_bits()))
        }
        b'd' => Ok(value.to_bits()),
        _ => unreachable!("float scalar format"),
    }
}

/// Whether an integer format code is signed; `None` for every other code (`P` included).
const fn integer_signed(code: u8) -> Option<bool> {
    match code {
        b'b' | b'h' | b'i' | b'l' | b'q' | b'n' => Some(true),
        b'B' | b'H' | b'I' | b'L' | b'Q' | b'N' => Some(false),
        _ => None,
    }
}

/// An immediate int's bytes in a field of `size` (at most 8) bytes, or `None` when it is out
/// of range (the general path raises CPython's message).
fn small_integer(value: i64, size: usize, signed: bool, order: ByteOrder) -> Option<[u8; 8]> {
    let bits = size as u32 * 8;
    let fits = if signed {
        bits >= 64 || matches!(value >> (bits - 1), 0 | -1)
    } else {
        value >= 0 && (bits >= 64 || value >> bits == 0)
    };
    if !fits {
        return None;
    }
    let mut data = [0_u8; 8];
    match order {
        ByteOrder::Little => data[..size].copy_from_slice(&value.to_le_bytes()[..size]),
        ByteOrder::Big => data[..size].copy_from_slice(&value.to_be_bytes()[8 - size..]),
    }
    Some(data)
}

/// Reads an integer field of at most 8 bytes.
fn read_integer(rt: &mut Rt, data: &[u8], signed: bool, order: ByteOrder) -> PyResult<Value> {
    let size = data.len();
    let mut word = [0_u8; 8];
    let raw = match order {
        ByteOrder::Little => {
            word[..size].copy_from_slice(data);
            u64::from_le_bytes(word)
        }
        ByteOrder::Big => {
            word[8 - size..].copy_from_slice(data);
            u64::from_be_bytes(word)
        }
    };
    if signed {
        let shift = 64 - size as u32 * 8;
        int::from_i64(rt, ((raw << shift) as i64) >> shift)
    } else {
        int::from_i128(rt, i128::from(raw))
    }
}

fn word(target: &mut [u8], bits: u64, order: ByteOrder) {
    let little = order == ByteOrder::Little;
    let size = target.len();
    for (index, byte) in target.iter_mut().enumerate() {
        let shift = if little { index } else { size - index - 1 } * 8;
        *byte = (bits >> shift) as u8;
    }
}

fn scalar(rt: &mut Rt, format: &Compiled, field: &Field, value: Value) -> PyResult<[u8; 16]> {
    let mut result = [0; 16];
    let code = field.code;
    if code == b'c' {
        if !rt.has_type_flags(value, TypeFlags::BYTES_SUBCLASS) || bytes::len(value) != Some(1) {
            return Err(super::error(
                rt,
                "char format requires a bytes object of length 1",
            ));
        }
        buffer::with_bytes(rt, value, |data| result[0] = data[0])?;
        return Ok(result);
    }
    if code == b'?' {
        result[0] = u8::from(number::truthy(rt, value)?);
        return Ok(result);
    }
    let bits = if matches!(code, b'd'..=b'f') {
        let converted = real(rt, value)?;
        float_bits(rt, converted, code, FloatOverflow::Checked)?
    } else {
        let integer = index(rt, value)?;
        if code == b'P' {
            let magnitude =
                magnitude(integer).ok_or_else(|| super::error(rt, "int too large to convert"))?;
            let bits = field.size * 8;
            let negative = int::is_negative(integer);
            let maximum = if negative {
                1_u128 << (bits - 1)
            } else {
                (1_u128 << bits) - 1
            };
            if u128::from(magnitude) > maximum {
                return Err(super::error(rt, "int too large to convert"));
            }
            if negative {
                magnitude.wrapping_neg()
            } else {
                magnitude
            }
        } else {
            let unsigned = matches!(code, b'B' | b'H' | b'I' | b'L' | b'Q' | b'N');
            if unsigned {
                if int::is_negative(integer) {
                    return Err(range(rt, field, Signedness::Unsigned));
                }
                let value =
                    magnitude(integer).ok_or_else(|| range(rt, field, Signedness::Unsigned))?;
                if u128::from(value) >= 1_u128 << (field.size * 8) {
                    return Err(range(rt, field, Signedness::Unsigned));
                }
                value
            } else {
                let value =
                    int::to_i64(integer).ok_or_else(|| range(rt, field, Signedness::Signed))?;
                let bits = field.size * 8;
                let maximum = (1_i128 << (bits - 1)) - 1;
                if i128::from(value) < -maximum - 1 || i128::from(value) > maximum {
                    return Err(range(rt, field, Signedness::Signed));
                }
                value as u64
            }
        }
    };
    word(&mut result[..field.size], bits, format.order);
    Ok(result)
}

/// Destination of a pack operation, accessed only between conversion callbacks.
pub(super) enum Target<'a> {
    /// Construction-private output bytes.
    Bytes(&'a mut [u8]),
    /// A pinned writable exporter and its record offset.
    Buffer(Value, usize),
}

impl Target<'_> {
    fn write(&mut self, rt: &mut Rt, offset: usize, data: &[u8]) -> PyResult<()> {
        match self {
            Self::Bytes(output) => output[offset..offset + data.len()].copy_from_slice(data),
            Self::Buffer(value, start) => {
                let mut view = buffer::get(rt, *value, buffer::BufferFlags::WRITABLE)?;
                let output = view
                    .as_mut_slice()
                    .expect("validated contiguous writable destination");
                output[*start + offset..*start + offset + data.len()].copy_from_slice(data);
            }
        }
        Ok(())
    }
}

/// Packs in format order, preserving CPython's earlier writes when a later value fails.
pub(super) fn pack(
    rt: &mut Rt,
    format: &Compiled,
    args: &[Value],
    target: &mut Target<'_>,
) -> PyResult<()> {
    let mut argument = 0;
    for field in &format.fields {
        for repeat in 0..field.repeat {
            let value = args[argument];
            argument += 1;
            let offset = field.offset + repeat * field.size;
            if matches!(field.code, b's' | b'p') {
                if !rt.has_type_flags(value, TypeFlags::BYTES_SUBCLASS)
                    && !rt.has_type_flags(value, TypeFlags::BYTEARRAY_SUBCLASS)
                {
                    return Err(super::error(
                        rt,
                        format!(
                            "argument for '{}' must be a bytes object",
                            char::from(field.code)
                        ),
                    ));
                }
                if field.size == 0 {
                    continue;
                }
                buffer::with_bytes_rt(rt, value, |rt, data| {
                    let pascal = usize::from(field.code == b'p');
                    let size = data.len().min(field.size - pascal);
                    if pascal != 0 {
                        target.write(rt, offset, &[size.min(255) as u8])?;
                    }
                    target.write(rt, offset + pascal, &data[..size])
                })?;
            } else if matches!(field.code, b'F' | b'D') {
                let (real, imaginary) = complex_parts(rt, value)?;
                let code = if field.code == b'F' { b'f' } else { b'd' };
                let size = field.size / 2;
                // Host-endian complex writers use native narrowing, which permits
                // f32 overflow. Foreign-endian writers use checked scalar writers.
                let overflow = if format.order.is_native() {
                    FloatOverflow::Native
                } else {
                    FloatOverflow::Checked
                };
                let mut data = [0_u8; 8];
                word(
                    &mut data[..size],
                    float_bits(rt, real, code, overflow)?,
                    format.order,
                );
                target.write(rt, offset, &data[..size])?;
                word(
                    &mut data[..size],
                    float_bits(rt, imaginary, code, overflow)?,
                    format.order,
                );
                target.write(rt, offset + size, &data[..size])?;
            } else if let Some(signed) = integer_signed(field.code)
                && value.is_int_or_bool()
                && let Some(data) = small_integer(value.as_int(), field.size, signed, format.order)
            {
                target.write(rt, offset, &data[..field.size])?;
            } else {
                let data = scalar(rt, format, field, value)?;
                target.write(rt, offset, &data[..field.size])?;
            }
        }
    }
    Ok(())
}

fn decode(rt: &mut Rt, code: u8, data: &[u8], order: ByteOrder) -> PyResult<Value> {
    let code = match (code, data.len()) {
        (b'l', 4) => b'i',
        (b'L', 4) => b'I',
        _ => code,
    };
    if order.is_native() || data.len() == 1 {
        buffer::unpack_native_element(rt, code, data)
    } else {
        let mut native = [0; 8];
        for (target, source) in native[..data.len()].iter_mut().zip(data.iter().rev()) {
            *target = *source;
        }
        buffer::unpack_native_element(rt, code, &native[..data.len()])
    }
}

/// Decodes one complete record directly into a traced construction-private tuple.
pub(super) fn unpack(rt: &mut Rt, format: &Compiled, data: &[u8]) -> PyResult<Value> {
    let result = tuple::new_uninitialized(rt, format.count)?;
    let mut index = 0;
    for field in &format.fields {
        for repeat in 0..field.repeat {
            let offset = field.offset + repeat * field.size;
            let data = &data[offset..offset + field.size];
            let value = match field.code {
                b's' => bytes::from_bytes(rt, data)?,
                b'p' => {
                    let size = data
                        .first()
                        .map_or(0, |&size| usize::from(size).min(data.len() - 1));
                    bytes::from_bytes(
                        rt,
                        if data.is_empty() {
                            data
                        } else {
                            &data[1..=size]
                        },
                    )?
                }
                b'F' | b'D' => {
                    let size = field.size / 2;
                    let code = if field.code == b'F' { b'f' } else { b'd' };
                    let real = decode(rt, code, &data[..size], format.order)?;
                    let imaginary = decode(rt, code, &data[size..], format.order)?;
                    complex::new(rt, real.as_f64(), imaginary.as_f64())?
                }
                code => match integer_signed(code) {
                    Some(signed) => read_integer(rt, data, signed, format.order)?,
                    None => decode(rt, code, data, format.order)?,
                },
            };
            // SAFETY: the tuple is private and each initialized slot is written once.
            unsafe { tuple::set_initial_item(rt, result, index, value) };
            index += 1;
        }
    }
    Ok(result.value(rt))
}
