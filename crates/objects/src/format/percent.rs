//! The old-style text and binary interpolation protocols.

use core::iter::repeat_n;

use abi::Value;

use super::spec::{Spec, pad, signed_digits};
use super::{TextOutput, decimal_digits, float_digits, integer_float};
use crate::call::call_slot;
use crate::error::{ErrArg, Exc, PyResult};
use crate::layout::Gc;
use crate::names::Slot;
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::string::{self, Str};
use crate::tuple::{self, Tuple};
use crate::typeobj::TypeFlags;
use crate::{bytes, container, int, number, repr, typeops};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Domain {
    Text,
    Binary,
}

struct Arguments {
    original: Value,
    tuple: Option<Gc<Tuple>>,
    position: usize,
    single: Option<Value>,
    mapping: bool,
}

impl Arguments {
    fn new(rt: &Rt, value: Value, domain: Domain) -> Self {
        let tuple = Gc::<Tuple>::downcast(value);
        let excluded = rt.has_type_flags(value, TypeFlags::STR_SUBCLASS)
            || domain == Domain::Binary
                && rt
                    .type_of(value)
                    .flags()
                    .intersects(TypeFlags::BYTES_SUBCLASS.union(TypeFlags::BYTEARRAY_SUBCLASS));
        let mapping =
            tuple.is_none() && !excluded && rt.type_of(value).slot(Slot::GetItem).is_some();
        Self {
            original: value,
            tuple,
            position: 0,
            single: Some(value),
            mapping,
        }
    }

    fn next(&mut self, rt: &mut Rt) -> PyResult<Value> {
        if let Some(tuple) = self.tuple {
            if self.position < tuple::len(tuple) {
                let index = int::from_i64(rt, self.position as i64)?;
                self.position += 1;
                return tuple::getitem(rt, tuple, index);
            }
        } else if let Some(value) = self.single.take() {
            return Ok(value);
        }
        Err(rt.raise(Exc::TypeError, "not enough arguments for format string"))
    }

    fn finish(&self, rt: &mut Rt, domain: Domain) -> PyResult<()> {
        let remaining = self.tuple.map_or_else(
            || !self.mapping && self.single.is_some(),
            |t| self.position < tuple::len(t),
        );
        if remaining {
            let message = if domain == Domain::Text {
                "not all arguments converted during string formatting"
            } else {
                "not all arguments converted during bytes formatting"
            };
            return Err(rt.raise(Exc::TypeError, message));
        }
        Ok(())
    }
}

/// Interpolates a text percent template with tuple, single-value or mapping arguments.
pub fn percent_str(rt: &mut Rt, fmt: Gc<Str>, args: Value) -> PyResult<Value> {
    if !string::code_points(fmt).any(|c| c == 37) {
        Arguments::new(rt, args, Domain::Text).finish(rt, Domain::Text)?;
        return Ok(if string::len(fmt) == 0 {
            rt.consts.empty_str
        } else {
            fmt.value(rt)
        });
    }
    let template: Vec<u32> = string::code_points(fmt).collect();
    interpolate(rt, &template, args, Domain::Text)?.finish(rt)
}

/// Interpolates a bytes or bytearray template, preserving the template's storage family.
pub fn percent_bytes(rt: &mut Rt, fmt: Value, args: Value) -> PyResult<Value> {
    let template = bytes::as_vec(fmt).expect("binary formatting receiver is bytes or bytearray");
    let template: Vec<u32> = template.into_iter().map(u32::from).collect();
    let text = interpolate(rt, &template, args, Domain::Binary)?.into_points();
    let data: Vec<u8> = text.into_iter().map(|c| c as u8).collect();
    let result = bytes::from_bytes(rt, &data)?;
    if rt.has_type_flags(fmt, TypeFlags::BYTEARRAY_SUBCLASS) {
        let class = rt.ty(BuiltinType::ByteArray);
        typeops::call_type(rt, class, &[result], Value::NONE)
    } else {
        Ok(result)
    }
}

fn interpolate(rt: &mut Rt, template: &[u32], args: Value, domain: Domain) -> PyResult<TextOutput> {
    let mut arguments = Arguments::new(rt, args, domain);
    let mut output = TextOutput::Empty;
    let mut at = 0;
    while at < template.len() {
        if template[at] != 37 {
            let count = template[at..]
                .iter()
                .position(|c| *c == 37)
                .unwrap_or(template.len() - at);
            output.write_points(rt, &template[at..at + count])?;
            at += count;
            continue;
        }
        at += 1;
        if template.get(at) == Some(&37) {
            output.write_points(rt, &[37])?;
            at += 1;
            continue;
        }
        if at == template.len() {
            return Err(rt.raise(Exc::ValueError, "incomplete format"));
        }
        if template[at] == 40 {
            if !arguments.mapping {
                return Err(rt.raise(Exc::TypeError, "format requires a mapping"));
            }
            at += 1;
            let start = at;
            let mut depth = 1;
            while at < template.len() {
                match template[at] {
                    40 => depth += 1,
                    41 => depth -= 1,
                    _ => {}
                }
                if depth == 0 {
                    break;
                }
                at += 1;
            }
            if depth != 0 {
                return Err(rt.raise(Exc::ValueError, "incomplete format key"));
            }
            let key = if domain == Domain::Text {
                string::from_code_points(rt, &template[start..at])?
            } else {
                let data: Vec<u8> = template[start..at].iter().map(|c| *c as u8).collect();
                bytes::from_bytes(rt, &data)?
            };
            arguments.single = Some(container::getitem(rt, arguments.original, key)?);
            at += 1;
        }
        let mut spec = Spec::empty(0);
        let mut left = false;
        let mut zero = false;
        while let Some(flag) = template.get(at) {
            match *flag {
                45 => left = true,
                43 => spec.sign = Some(43),
                32 => {
                    if spec.sign.is_none() {
                        spec.sign = Some(32);
                    }
                }
                35 => spec.alternate = true,
                48 => zero = true,
                _ => break,
            }
            at += 1;
        }
        if template.get(at) == Some(&42) {
            let value = arguments.next(rt)?;
            let width = star(rt, value, Star::Width)?;
            if width < 0 {
                left = true;
            }
            spec.width = if width == isize::MIN {
                0
            } else {
                width.unsigned_abs()
            };
            at += 1;
        } else {
            spec.width = decimal(rt, template, &mut at, "width too big")?;
        }
        if template.get(at) == Some(&46) {
            at += 1;
            let precision = if template.get(at) == Some(&42) {
                let value = arguments.next(rt)?;
                let precision = star(rt, value, Star::Precision)?.max(0) as usize;
                at += 1;
                precision
            } else {
                decimal(rt, template, &mut at, "precision too big")?
            };
            if precision > i32::MAX as usize {
                return Err(rt.raise(Exc::ValueError, "precision too big"));
            }
            spec.precision = Some(precision);
        }
        if template
            .get(at)
            .is_some_and(|c| matches!(c, 104 | 108 | 76))
        {
            at += 1;
        }
        let Some(kind) = template.get(at).copied() else {
            return Err(rt.raise(Exc::ValueError, "incomplete format"));
        };
        let index = at;
        at += 1;
        let argument = arguments.next(rt)?;
        spec.kind = kind;
        spec.align = Some(if left {
            60
        } else if zero {
            61
        } else {
            62
        });
        spec.fill = if zero && !left { 48 } else { 32 };
        let text = match kind {
            100 | 105 | 117 | 111 | 120 | 88 => integer(rt, argument, &spec)?,
            101 | 69 | 102 | 70 | 103 | 71 => {
                let value = real_number(rt, argument, domain)?;
                let (digits, negative) = float_digits(rt, value, &spec)?;
                signed_digits(rt, &digits, negative, "", 3, &spec)?
            }
            99 => {
                let character = character(rt, argument, domain)?;
                spec.fill = 32;
                spec.align = Some(if left { 60 } else { 62 });
                pad(rt, vec![character], &spec, 62, 0)?
            }
            115 | 114 | 97 | 98 if kind != 98 || domain == Domain::Binary => {
                let mut text = if domain == Domain::Text {
                    let value = text_conversion(rt, argument, kind)?;
                    let text = Gc::<Str>::downcast(value).expect("text conversion returns str");
                    let length = string::len(text);
                    if spec.width <= length && spec.precision.is_none_or(|p| p >= length) {
                        output.write_value(rt, value)?;
                        continue;
                    }
                    string::code_points(text)
                        .take(spec.precision.unwrap_or(length))
                        .collect()
                } else {
                    binary_conversion(rt, argument, kind)?
                };
                if let Some(precision) = spec.precision {
                    text.truncate(precision);
                }
                spec.fill = 32;
                spec.align = Some(if left { 60 } else { 62 });
                pad(rt, text, &spec, 62, 0)?
            }
            _ => {
                if domain == Domain::Binary && kind >= 128 {
                    return Err(rt.raise(
                        Exc::OverflowError,
                        "character argument not in range(0x110000)",
                    ));
                }
                let character = if (32..127).contains(&kind) {
                    char::from_u32(kind).expect("ASCII")
                } else {
                    '?'
                };
                return Err(rt.raise(
                    Exc::ValueError,
                    format_args!(
                        "unsupported format character '{character}' (0x{kind:x}) at index {index}"
                    ),
                ));
            }
        };
        output.write_points(rt, &text)?;
    }
    arguments.finish(rt, domain)?;
    Ok(output)
}

fn decimal(
    rt: &mut Rt,
    template: &[u32],
    at: &mut usize,
    message: &'static str,
) -> PyResult<usize> {
    let mut value = 0_usize;
    while let Some(c) = template.get(*at).copied().filter(|c| (48..=57).contains(c)) {
        value = value
            .checked_mul(10)
            .and_then(|v| v.checked_add((c - 48) as usize))
            .filter(|v| isize::try_from(*v).is_ok())
            .ok_or_else(|| rt.raise(Exc::ValueError, message))?;
        *at += 1;
    }
    Ok(value)
}

#[derive(Clone, Copy)]
enum Star {
    Width,
    Precision,
}

fn star(rt: &mut Rt, value: Value, kind: Star) -> PyResult<isize> {
    if !rt.has_type_flags(value, TypeFlags::INT_SUBCLASS) {
        return Err(rt.raise(Exc::TypeError, "* wants int"));
    }
    let value = int::to_exact(rt, value)?;
    let message = match kind {
        Star::Width => "Python int too large to convert to C ssize_t",
        Star::Precision => "Python int too large to convert to C int",
    };
    let value = int::to_i64(value).ok_or_else(|| rt.raise(Exc::OverflowError, message))?;
    if matches!(kind, Star::Precision) && i32::try_from(value).is_err() {
        return Err(rt.raise(Exc::OverflowError, message));
    }
    Ok(value as isize)
}

fn integer(rt: &mut Rt, argument: Value, spec: &Spec) -> PyResult<Vec<u32>> {
    let decimal = matches!(spec.kind, 100 | 105 | 117);
    let value = if decimal {
        number::to_int(rt, argument)
    } else {
        number::index(rt, argument)
    };
    let value = match value {
        Err(_) if rt.catch(Exc::TypeError) => {
            let kind = char::from_u32(spec.kind).expect("integer presentation is ASCII");
            let required = if decimal {
                "a real number"
            } else {
                "an integer"
            };
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "%{kind} format: {required} is required, not {}",
                    rt.type_name(argument)
                ),
            ));
        }
        other => other?,
    };
    let radix = match spec.kind {
        111 => 8,
        120 | 88 => 16,
        _ => 10,
    };
    let mut digits = if radix == 10 {
        decimal_digits(rt, value)?
    } else {
        int::radix_text(value, radix)
    };
    if spec.kind == 88 {
        digits.make_ascii_uppercase();
    }
    let zeros = spec.precision.unwrap_or(0).saturating_sub(digits.len());
    if zeros != 0 {
        let mut padded = String::new();
        padded
            .try_reserve(zeros.saturating_add(digits.len()))
            .map_err(|_| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
        padded.extend(repeat_n('0', zeros));
        padded.push_str(&digits);
        digits = padded;
    }
    let prefix = if spec.alternate {
        match spec.kind {
            111 => "0o",
            120 => "0x",
            88 => "0X",
            _ => "",
        }
    } else {
        ""
    };
    signed_digits(rt, &digits, int::is_negative(value), prefix, 3, spec)
}

fn real_number(rt: &mut Rt, argument: Value, domain: Domain) -> PyResult<f64> {
    if argument.is_float() {
        return Ok(argument.as_f64());
    }
    if rt.has_type_flags(argument, TypeFlags::FLOAT_SUBCLASS) {
        return Ok(rt
            .fields(argument)
            .expect("float subclass has fields")
            .get(0)
            .as_f64());
    }
    if rt.has_type_flags(argument, TypeFlags::INT_SUBCLASS) {
        let value = int::to_exact(rt, argument)?;
        return integer_float(rt, value);
    }
    if let Some(value) = call_slot(rt, Slot::Float, argument, &[])? {
        if value.is_float() {
            return Ok(value.as_f64());
        }
        if rt.has_type_flags(value, TypeFlags::FLOAT_SUBCLASS) {
            return Ok(rt
                .fields(value)
                .expect("float subclass has fields")
                .get(0)
                .as_f64());
        }
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "{}.__float__ returned non-float (type {})",
                rt.type_name(argument),
                rt.type_name(value)
            ),
        ));
    }
    if rt.type_of(argument).slot(Slot::Index).is_some() {
        let value = number::index(rt, argument)?;
        return integer_float(rt, value);
    }
    let prefix = if domain == Domain::Binary {
        "float argument required, not"
    } else {
        "must be real number, not"
    };
    Err(rt.raise(
        Exc::TypeError,
        format_args!("{prefix} {}", rt.type_name(argument)),
    ))
}

fn binary_conversion(rt: &mut Rt, argument: Value, kind: u32) -> PyResult<Vec<u32>> {
    if matches!(kind, 115 | 98) {
        if let Some(data) = bytes::as_vec(argument) {
            return Ok(data.into_iter().map(u32::from).collect());
        }
        if let Some(value) = call_slot(rt, Slot::Bytes, argument, &[])? {
            if rt.has_type_flags(value, TypeFlags::BYTES_SUBCLASS) {
                return Ok(bytes::as_vec(value)
                    .expect("bytes family")
                    .into_iter()
                    .map(u32::from)
                    .collect());
            }
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "__bytes__ returned non-bytes (type {})",
                    rt.type_name(value)
                ),
            ));
        }
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "%b requires a bytes-like object, or an object that implements __bytes__, not '{}'",
                rt.type_name(argument)
            ),
        ));
    }
    let text = repr::ascii(rt, argument)?;
    Ok(
        string::code_points(Gc::<Str>::downcast(text).expect("text conversion returns str"))
            .collect(),
    )
}

fn text_conversion(rt: &mut Rt, argument: Value, kind: u32) -> PyResult<Value> {
    match kind {
        97 => repr::ascii(rt, argument),
        114 => repr::repr(rt, argument),
        _ => repr::to_str(rt, argument),
    }
}

fn character(rt: &mut Rt, argument: Value, domain: Domain) -> PyResult<u32> {
    if domain == Domain::Text {
        if let Some(text) = Gc::<Str>::downcast(argument) {
            let len = string::len(text);
            if len == 1 {
                return Ok(string::code_point_at(text, 0));
            }
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "%c requires an int or a unicode character, not a string of length {len}"
                ),
            ));
        }
    } else if let Some(data) = bytes::as_vec(argument)
        && data.len() == 1
    {
        return Ok(u32::from(data[0]));
    }
    let value = match number::index(rt, argument) {
        Err(_) if rt.catch(Exc::TypeError) => {
            let required = if domain == Domain::Text {
                "%c requires an int or a unicode character, not"
            } else {
                "%c requires an integer in range(256) or a single byte, not"
            };
            return Err(rt.raise(
                Exc::TypeError,
                format_args!("{required} {}", rt.type_name(argument)),
            ));
        }
        other => other?,
    };
    let limit = if domain == Domain::Text {
        0x110000
    } else {
        256
    };
    if let Some(value) = int::to_i64(value).filter(|v| (0..limit).contains(v)) {
        return Ok(value as u32);
    }
    let message = if domain == Domain::Text {
        "%c arg not in range(0x110000)"
    } else {
        "%c arg not in range(256)"
    };
    Err(rt.raise(Exc::OverflowError, message))
}
