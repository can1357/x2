//! Python's numeric and text format languages, percent interpolation and replacement fields.

mod compact;
pub mod fields;
mod percent;
mod spec;

use core::fmt::Write;
use core::hint::cold_path;
use core::iter::repeat_n;
use core::mem::MaybeUninit;
use core::slice;

use abi::{Kind, RootRange, Value};

use crate::error::{ErrArg, Exc, PyResult};
use crate::layout::Gc;
use crate::runtime::Rt;
use crate::string::{self, Str};
use crate::{float, int, repr};
use spec::{Spec, pad, reserve, signed_digits};

pub use compact::{
    AsciiPlan, LengthShape, build_plan, compact_spec, format_compact, js_template_word,
    length_kind, length_shape, plan_length,
};

pub use fields::{
    formatter_field_name_first, formatter_field_name_next, formatter_parser_next, str_format,
    str_format_map,
};
pub use percent::{PercentPart, percent_bytes, percent_plan, percent_str};

// CPython's string writer retains its first non-empty str verbatim until another
// write occurs. Even a later empty field forces a copy; leading empty fields do not.
enum TextOutput {
    Empty,
    Single(Value),
    Buffer(Vec<u32>),
}

/// The most scratch buffers kept, and the largest capacity a kept buffer may have.
const SCRATCH_BUFFERS: usize = 4;
const SCRATCH_CAPACITY: usize = 1 << 16;

/// An empty code-point buffer, reusing one a previous format returned.
fn take_scratch(rt: &mut Rt) -> Vec<u32> {
    rt.shared.get_mut().text_scratch.pop().unwrap_or_default()
}

/// Hands a code-point buffer back for reuse by the next format (nested formats each take
/// their own).
fn return_scratch(rt: &mut Rt, mut points: Vec<u32>) {
    if rt.shared.get_mut().text_scratch.len() < SCRATCH_BUFFERS
        && points.capacity() <= SCRATCH_CAPACITY
    {
        points.clear();
        rt.shared.get_mut().text_scratch.push(points);
    }
}

impl TextOutput {
    fn buffer(&mut self, rt: &mut Rt) -> PyResult<&mut Vec<u32>> {
        if !matches!(self, Self::Buffer(_)) {
            let mut points = take_scratch(rt);
            if let Self::Single(value) = self {
                let text = Gc::<Str>::downcast(*value).expect("string writer input");
                reserve(rt, &mut points, string::len(text))?;
                string::push_points(&mut points, text);
            }
            *self = Self::Buffer(points);
        }
        match self {
            Self::Buffer(points) => Ok(points),
            _ => unreachable!("materialized string writer"),
        }
    }

    fn write_value(&mut self, rt: &mut Rt, value: Value) -> PyResult<()> {
        let text = Gc::<Str>::downcast(value).expect("string writer input");
        if matches!(self, Self::Empty) {
            if string::len(text) != 0 {
                *self = Self::Single(value);
            }
        } else {
            let points = self.buffer(rt)?;
            reserve(rt, points, string::len(text))?;
            string::push_points(points, text);
        }
        Ok(())
    }

    fn write_points(&mut self, rt: &mut Rt, source: &[u32]) -> PyResult<()> {
        if source.is_empty() && matches!(self, Self::Empty) {
            return Ok(());
        }
        let points = self.buffer(rt)?;
        reserve(rt, points, source.len())?;
        points.extend_from_slice(source);
        Ok(())
    }

    fn finish(self, rt: &mut Rt) -> PyResult<Value> {
        match self {
            Self::Empty => Ok(rt.shared.get_mut().consts.empty_str),
            Self::Single(value) => Ok(value),
            Self::Buffer(points) => {
                let result = string::from_code_points(rt, &points);
                return_scratch(rt, points);
                result
            }
        }
    }

    fn into_points(self) -> Vec<u32> {
        match self {
            Self::Empty => Vec::new(),
            Self::Single(value) => {
                string::code_points(Gc::<Str>::downcast(value).expect("string writer input"))
                    .collect()
            }
            Self::Buffer(points) => points,
        }
    }
}

/// Formats one f-string field; `UNBOUND` denotes an omitted spec, otherwise `spec` must be a str.
///
/// Conversion codes are 0 (none), 1 (str), 2 (repr), and 3 (ascii).
pub fn format_value(rt: &mut Rt, value: Value, spec: Value, conversion: u32) -> PyResult<Value> {
    debug_assert!(conversion <= 3, "invalid FORMAT_VALUE conversion");
    if spec.is_unbound() && conversion == 0 && value.is_int() {
        return compact::decimal(rt, value);
    }
    let spec = if spec.is_unbound() {
        rt.shared.get_mut().consts.empty_str
    } else {
        spec
    };
    if let Some(text) = Gc::<Str>::downcast(spec)
        && let Some(word) = compact_spec(value, text, conversion)
    {
        return format_compact(rt, value, word);
    }
    let value = match conversion {
        1 => repr::to_str(rt, value)?,
        2 => repr::repr(rt, value)?,
        3 => repr::ascii(rt, value)?,
        _ => value,
    };
    if let Some(text) = Gc::<Str>::downcast(spec)
        && string::len(text) == 0
    {
        match value.kind() {
            Kind::Str => return Ok(value),
            Kind::Int | Kind::BigInt | Kind::Float => return repr::to_str(rt, value),
            _ => {}
        }
    }
    repr::format(rt, value, spec)
}

/// Concatenates already-formatted strings into an exact str with at most one allocation.
///
/// When only one part is non-empty the result is that part (an exact copy of a subclass
/// instance), as for a chain of `+`.
pub fn build_str(rt: &mut Rt, values: &[Value]) -> PyResult<Value> {
    if values.len() <= EXACT_PARTS
        && let Some(result) = exact_parts(rt, values)
    {
        return result;
    }
    build_parts::<false>(rt, values)
}

/// The most parts [`exact_parts`] joins.
const EXACT_PARTS: usize = 8;

/// [`build_str`] of at most [`EXACT_PARTS`] exact strs (an f-string's), each checked and
/// measured once; `None` for any other part or a length that does not fit.
#[inline]
fn exact_parts(rt: &mut Rt, values: &[Value]) -> Option<PyResult<Value>> {
    let mut texts = [MaybeUninit::<Gc<Str>>::uninit(); EXACT_PARTS];
    let mut length = 0_usize;
    let mut maximum = 0;
    let mut filled = 0_usize;
    let mut last_filled = None;
    for (slot, &value) in texts.iter_mut().zip(values) {
        let text = Gc::<Str>::exact(value)?;
        let n = string::len(text);
        if n != 0 {
            filled += 1;
            last_filled = Some(text);
        }
        length = length.checked_add(n)?;
        maximum = maximum.max(string::maximum_for(text));
        slot.write(text);
    }
    if isize::try_from(length).is_err() {
        cold_path();
        return None;
    }
    let Some(last) = last_filled else {
        return Some(Ok(rt.shared.get_mut().consts.empty_str));
    };
    if filled == 1 {
        return Some(Ok(last.value(rt)));
    }
    // SAFETY: the loop wrote the first `values.len()` slots.
    let texts = unsafe { slice::from_raw_parts(texts.as_ptr().cast::<Gc<Str>>(), values.len()) };
    Some(allocate_parts(rt, values, length, maximum).map(|output| {
        let mut position = 0;
        for &text in texts {
            string::copy_into(output, position, text);
            position += string::len(text);
        }
        output.value(rt)
    }))
}

/// An untagged JS template joins UTF-16, not code points. Check the boundary of
/// each nonempty part while measuring the output, rather than scanning it twice.
pub fn build_js_str(rt: &mut Rt, values: &[Value]) -> PyResult<Value> {
    match values {
        [a, b] => if let (Some(a), Some(b)) = (Gc::<Str>::exact(*a), Gc::<Str>::exact(*b)) {
            return string::concat_utf16(rt, a, b);
        },
        [a, b, c] => if let (Some(a), Some(b), Some(c)) = (Gc::<Str>::exact(*a), Gc::<Str>::exact(*b), Gc::<Str>::exact(*c)) {
            return js_template(rt, [a, b, c]);
        },
        [a, b, c, d] => if let (Some(a), Some(b), Some(c), Some(d)) = (
            Gc::<Str>::exact(*a), Gc::<Str>::exact(*b), Gc::<Str>::exact(*c), Gc::<Str>::exact(*d),
        ) {
            return js_template(rt, [a, b, c, d]);
        },
        _ => {
            let narrow = match values {
                [_, _, _, _, _] => narrow_template(rt, values.first_chunk::<5>().expect("matched five parts")),
                [_, _, _, _, _, _] => narrow_template(rt, values.first_chunk::<6>().expect("matched six parts")),
                [_, _, _, _, _, _, _] => narrow_template(rt, values.first_chunk::<7>().expect("matched seven parts")),
                [_, _, _, _, _, _, _, _] => narrow_template(rt, values.first_chunk::<8>().expect("matched eight parts")),
                _ => None,
            };
            if let Some(result) = narrow { return result; }
        }
    }
    build_parts::<true>(rt, values)
}

/// Joining nonempty one-byte strings needs neither widening nor surrogate checks.
fn narrow_template<const N: usize>(rt: &mut Rt, values: &[Value; N]) -> Option<PyResult<Value>> {
    let texts = values.map(Gc::<Str>::exact);
    let mut pieces = [&[][..]; N];
    let mut length = 0_usize;
    let mut ascii = true;
    for (piece, text) in pieces.iter_mut().zip(&texts) {
        let text = text.as_ref()?;
        *piece = text.narrow()?;
        if piece.is_empty() {
            return None;
        }
        length = length.checked_add(piece.len())?;
        ascii &= string::is_ascii(*text);
    }
    if length > isize::MAX as usize {
        return None;
    }
    // The collector is nonmoving. Rooting `values` keeps the borrowed payloads
    // (including the backing storage of a prefix string) live across allocation.
    Some(allocate_parts(rt, values, length, if ascii { 127 } else { 255 }).map(|output| {
        let mut at = 0;
        for piece in pieces {
            string::write_latin1(output, at, piece);
            at += piece.len();
        }
        output.value(rt)
    }))
}

/// An untagged template made from an already-typed, native-stack window of strings.
///
/// The first pass checks boundaries only when needed; the second copies from the same typed
/// references. No second type check or root list.
pub fn js_template<const N: usize>(rt: &mut Rt, texts: [Gc<Str>; N]) -> PyResult<Value> {
    if let Some(joined) = string::template_in_place(rt, &texts) {
        return joined;
    }
    if let Some(joined) = string::join_narrow(rt, texts) {
        return joined;
    }
    let mut length = 0usize;
    let mut maximum = 0;
    let mut last = None;
    let mut filled = 0;
    for &text in &texts {
        let n = string::len(text);
        if n == 0 { continue; }
        if last.is_some_and(|prev| string::joins_surrogates(prev, text)) {
            let values = texts.map(|s| s.value(rt));
            return string::concat_utf16_parts(rt, &values);
        }
        length = length.checked_add(n).filter(|n| isize::try_from(*n).is_ok())
            .ok_or_else(|| rt.raise(Exc::OverflowError, "join() result is too long for a Python string"))?;
        maximum = maximum.max(string::maximum_for(text));
        filled += 1;
        last = Some(text);
    }
    let Some(last) = last else { return Ok(rt.shared.get().consts.empty_str) };
    if filled == 1 { return string::exact(rt, last); }
    let output = string::unfilled_allocation(rt, length, maximum)?;
    let mut at = 0;
    for text in texts {
        string::copy_into(output, at, text);
        at += string::len(text);
    }
    Ok(output.value(rt))
}

#[inline]
fn allocate_parts(rt: &mut Rt, values: &[Value], length: usize, maximum: u32) -> PyResult<Gc<Str>> {
    let mut roots = RootRange::new(values.as_ptr(), values.len());
    // SAFETY: the immutable input slice and root node remain fixed across this allocation.
    unsafe { rt.th.link_roots(&raw mut roots) };
    let output = string::unfilled_allocation(rt, length, maximum);
    // SAFETY: linked above; unlink before propagating an allocation failure.
    unsafe { rt.th.unlink_roots(&raw mut roots) };
    output
}

fn build_parts<const JS: bool>(rt: &mut Rt, values: &[Value]) -> PyResult<Value> {
    let mut length = 0_usize;
    let mut maximum = 0;
    let mut filled = 0_usize;
    let mut joins = false;
    let mut last_filled = None;
    for (index, &value) in values.iter().enumerate() {
        let Some(text) = Gc::<Str>::downcast(value) else {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "sequence item {index}: expected str instance, {} found",
                    rt.type_name(value)
                ),
            ));
        };
        if string::len(text) != 0 {
            if JS && let Some(last) = last_filled {
                joins |= string::joins_surrogates(last, text);
            }
            filled += 1;
            last_filled = Some(text);
        }
        length = length
            .checked_add(string::len(text))
            .filter(|n| isize::try_from(*n).is_ok())
            .ok_or_else(|| {
                rt.raise(
                    Exc::OverflowError,
                    "join() result is too long for a Python string",
                )
            })?;
        maximum = maximum.max(string::maximum_for(text));
    }
    if JS && joins {
        return string::concat_utf16_parts(rt, values);
    }
    if length == 0 {
        return Ok(rt.shared.get_mut().consts.empty_str);
    }
    if let (1, Some(text)) = (filled, last_filled) {
        return string::exact(rt, text);
    }
    let output = allocate_parts(rt, values, length, maximum)?;
    let mut position = 0;
    for &value in values {
        let text = Gc::<Str>::downcast(value).expect("validated immutable input");
        string::copy_into(output, position, text);
        position += string::len(text);
    }
    Ok(output.value(rt))
}

/// Formats an exact integer or bool with Python's format mini-language.
pub fn format_int(rt: &mut Rt, value: Value, spec: Gc<Str>) -> PyResult<Value> {
    if let Some(word) = compact_spec(value, spec, 0) {
        return format_compact(rt, value, word);
    }
    if string::len(spec) == 0 {
        return repr::to_str(rt, value);
    }
    let type_name = if value.is_bool() { "bool" } else { "int" };
    let value = int::to_exact(rt, value)?;
    let parsed = Spec::parse(rt, spec, type_name, 100)?;
    let kind = parsed.kind;
    if matches!(kind, 101 | 69 | 102 | 70 | 103 | 71 | 37) {
        let number = integer_float(rt, value)?;
        return float_result(rt, number, &parsed);
    }
    if !matches!(kind, 98 | 99 | 100 | 110 | 111 | 120 | 88) {
        return Err(parsed.unknown(rt, type_name));
    }
    if parsed.precision.is_some() {
        return Err(rt.raise(
            Exc::ValueError,
            "Precision not allowed in integer format specifier",
        ));
    }
    if parsed.coerce_zero {
        return Err(rt.raise(
            Exc::ValueError,
            "Negative zero coercion (z) not allowed in integer format specifier",
        ));
    }
    if parsed.sign.is_some() && kind == 99 {
        return Err(rt.raise(
            Exc::ValueError,
            "Sign not allowed with integer format specifier 'c'",
        ));
    }
    if parsed.alternate && kind == 99 {
        return Err(rt.raise(
            Exc::ValueError,
            "Alternate form (#) not allowed with integer format specifier 'c'",
        ));
    }
    if kind == 99 {
        let number = int::to_i64(value).ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C long",
            )
        })?;
        if !(0..=0x10ffff).contains(&number) {
            return Err(rt.raise(Exc::OverflowError, "%c arg not in range(0x110000)"));
        }
        let text = pad(rt, vec![number as u32], &parsed, 62, 0)?;
        return string::from_code_points(rt, &text);
    }
    let negative = int::is_negative(value);
    let radix = match kind {
        98 => 2,
        111 => 8,
        120 | 88 => 16,
        _ => 10,
    };
    let mut digits = if radix == 10 {
        decimal_digits(rt, value)?
    } else {
        int::radix_text(value, radix)
    };
    if kind == 88 {
        digits.make_ascii_uppercase();
    }
    let prefix = if parsed.alternate {
        match kind {
            98 => "0b",
            111 => "0o",
            120 => "0x",
            88 => "0X",
            _ => "",
        }
    } else {
        ""
    };
    let group_size = if radix == 10 { 3 } else { 4 };
    let text = signed_digits(rt, &digits, negative, prefix, group_size, &parsed)?;
    string::from_code_points(rt, &text)
}

fn integer_float(rt: &mut Rt, value: Value) -> PyResult<f64> {
    let number = int::decimal_text(value)
        .parse::<f64>()
        .unwrap_or(f64::INFINITY);
    if number.is_infinite() {
        return Err(rt.raise(Exc::OverflowError, "int too large to convert to float"));
    }
    Ok(number)
}

fn decimal_digits(rt: &mut Rt, value: Value) -> PyResult<String> {
    let mut digits = int::decimal_text(value);
    if int::is_negative(value) {
        digits.remove(0);
    }
    let limit = rt.shared.get_mut().int_max_str_digits;
    if limit != 0 && digits.len() > limit {
        return Err(rt.raise(Exc::ValueError, format_args!("Exceeds the limit ({limit} digits) for integer string conversion; use sys.set_int_max_str_digits() to increase the limit")));
    }
    Ok(digits)
}

/// Formats a binary64 value with Python's format mini-language.
pub fn format_float(rt: &mut Rt, value: f64, spec: Gc<Str>) -> PyResult<Value> {
    let number = Value::from_f64(value);
    if let Some(word) = compact_spec(number, spec, 0) {
        return format_compact(rt, number, word);
    }
    let parsed = Spec::parse(rt, spec, "float", 0)?;
    float_result(rt, value, &parsed)
}

fn float_result(rt: &mut Rt, value: f64, spec: &Spec) -> PyResult<Value> {
    if !matches!(spec.kind, 0 | 101 | 69 | 102 | 70 | 103 | 71 | 110 | 37) {
        return Err(spec.unknown(rt, "float"));
    }
    let (digits, negative) = float_digits(rt, value, spec)?;
    let text = signed_digits(rt, &digits, negative, "", 3, spec)?;
    string::from_code_points(rt, &text)
}

/// Generates rounded digits using Rust's exact binary64 formatter, before grouping/padding.
fn float_digits(rt: &mut Rt, value: f64, spec: &Spec) -> PyResult<(String, bool)> {
    let mut text = String::new();
    let negative = float_digits_into(rt, value, spec, &mut text)?;
    Ok((text, negative))
}

/// [`float_digits`] into the empty `text`; true when the number shows a minus sign.
fn float_digits_into(rt: &mut Rt, value: f64, spec: &Spec, text: &mut String) -> PyResult<bool> {
    debug_assert!(text.is_empty(), "float digits start an empty buffer");
    let precision = spec.precision.unwrap_or(6);
    if precision > i32::MAX as usize {
        return Err(rt.raise(Exc::ValueError, "precision too big"));
    }
    let upper = matches!(spec.kind, 69..=71);
    let mut magnitude = value.abs();
    if spec.kind == 37 {
        magnitude *= 100.0;
    }
    let mut negative = value.is_sign_negative() && !value.is_nan();
    if magnitude.is_nan() {
        text.push_str("nan");
    } else if magnitude.is_infinite() {
        text.push_str("inf");
    } else {
        text.try_reserve(precision.saturating_add(400))
            .map_err(|_| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
        match spec.kind {
            0 if spec.precision.is_none() => text.push_str(&float::repr_text(magnitude)),
            101 | 69 => scientific(text, magnitude, precision),
            102 | 70 | 37 => fixed(text, magnitude, precision),
            _ => general(text, magnitude, precision.max(1), spec),
        }
        if spec.alternate && !text.contains('.') {
            let at = text.find('e').unwrap_or(text.len());
            text.insert(at, '.');
        }
        if spec.coerce_zero {
            let mantissa = text.split('e').next().unwrap_or(text.as_str());
            if mantissa.bytes().all(|c| c == b'0' || c == b'.') {
                negative = false;
            }
        }
    }
    if upper {
        text.make_ascii_uppercase();
    }
    if spec.kind == 37 {
        text.push('%');
    }
    Ok(negative)
}

/// Fraction digits past which every `f64` prints exactly: its decimal expansion has at most
/// 1074 fraction digits in fixed notation and 767 significant digits in scientific notation.
/// Rust's formatter rejects precisions above `u16::MAX`, so longer requests print this many
/// digits and pad with the zeros that follow.
const EXACT_FRACTION_DIGITS: usize = 1100;

/// Appends `value` with `precision` fraction digits to the empty `text`.
fn fixed(text: &mut String, value: f64, precision: usize) {
    let exact = precision.min(EXACT_FRACTION_DIGITS);
    write!(text, "{value:.exact$}").expect("String formatting is infallible");
    text.extend(core::iter::repeat_n('0', precision - exact));
}

/// Appends `value` in scientific notation with `precision` fraction digits and a signed
/// two-digit exponent to the empty `text`.
fn scientific(text: &mut String, value: f64, precision: usize) {
    let exact = precision.min(EXACT_FRACTION_DIGITS);
    write!(text, "{value:.exact$e}").expect("String formatting is infallible");
    let at = text.find('e').expect("scientific output has an exponent");
    let padding = precision - exact;
    if padding > 0 {
        text.insert_str(at, &"0".repeat(padding));
    }
    let at = text.find('e').expect("scientific output has an exponent");
    let exponent = text[at + 1..]
        .parse::<i32>()
        .expect("Rust emits a signed decimal exponent");
    text.truncate(at + 1);
    write!(text, "{exponent:+03}").expect("String formatting is infallible");
}

/// Appends `value` with `precision` significant digits in the general format to the empty
/// `text`.
fn general(text: &mut String, value: f64, precision: usize, spec: &Spec) {
    scientific(text, value, precision - 1);
    let at = text.find('e').expect("scientific output has an exponent");
    let exponent = text[at + 1..]
        .parse::<i32>()
        .expect("normalised exponent is decimal");
    // The mantissa, `d` or `d.ddd`, is what stays.
    text.truncate(at);
    let threshold = if spec.kind == 0 {
        precision.saturating_sub(1)
    } else {
        precision
    };
    let use_exponent = exponent < -4 || i64::from(exponent) >= threshold as i64;
    if !use_exponent {
        // The scientific mantissa has already been correctly rounded. Moving its decimal
        // point avoids a second conversion (and makes exponent rollover exact).
        let point = i64::from(exponent) + 1;
        if text.len() > 1 {
            text.remove(1);
        }
        let count = text.len() as i64;
        if point <= 0 {
            // At most three zeros: the exponent is -4 or more here.
            text.insert_str(0, &"0.000"[..2 + (-point) as usize]);
        } else if count > point {
            text.insert(point as usize, '.');
        } else {
            text.extend(repeat_n('0', (point - count) as usize));
        }
    }
    if !spec.alternate && text.contains('.') {
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
    }
    if spec.alternate && !text.contains('.') {
        text.push('.');
    }
    if use_exponent {
        write!(text, "e{exponent:+03}").expect("String formatting is infallible");
    } else if spec.kind == 0 && !text.contains('.') {
        text.push_str(".0");
    }
}

/// Formats a complex value; width applies to the assembled pair, not its components.
pub fn format_complex(rt: &mut Rt, real: f64, imag: f64, spec: Gc<Str>) -> PyResult<Value> {
    let parsed = Spec::parse(rt, spec, "complex", 0)?;
    if !matches!(parsed.kind, 0 | 101 | 69 | 102 | 70 | 103 | 71 | 110) {
        return Err(parsed.unknown(rt, "complex"));
    }
    if parsed.precision.is_some_and(|p| p > i32::MAX as usize) {
        return Err(rt.raise(Exc::ValueError, "precision too big"));
    }
    if parsed.fill == 48 {
        return Err(rt.raise(
            Exc::ValueError,
            "Zero padding is not allowed in complex format specifier",
        ));
    }
    if parsed.align == Some(61) {
        return Err(rt.raise(
            Exc::ValueError,
            "'=' alignment flag is not allowed in complex format specifier",
        ));
    }
    let mut component = parsed.clone();
    component.width = 0;
    component.align = None;
    if parsed.kind == 0 && parsed.precision.is_some() {
        component.kind = 103;
    }
    let omit_real = parsed.kind == 0 && real == 0.0 && !real.is_sign_negative();
    let parentheses = parsed.kind == 0 && !omit_real;
    let mut text = Vec::new();
    if parentheses {
        text.push(40);
    }
    if !omit_real {
        let (mut digits, negative) = float_digits(rt, real, &component)?;
        if parsed.kind == 0 && parsed.precision.is_none() {
            remove_integral_suffix(&mut digits, &parsed);
        }
        text.extend(signed_digits(rt, &digits, negative, "", 3, &component)?);
        component.sign = Some(43);
    }
    let (mut digits, negative) = float_digits(rt, imag, &component)?;
    if parsed.kind == 0 && parsed.precision.is_none() {
        remove_integral_suffix(&mut digits, &parsed);
    }
    text.extend(signed_digits(rt, &digits, negative, "", 3, &component)?);
    text.push(106);
    if parentheses {
        text.push(41);
    }
    let text = pad(rt, text, &parsed, 62, 0)?;
    string::from_code_points(rt, &text)
}

fn remove_integral_suffix(text: &mut String, spec: &Spec) {
    if text.ends_with(".0") {
        text.truncate(text.len() - if spec.alternate { 1 } else { 2 });
    }
}

/// Formats by code points; non-empty no-op specs retain non-empty strings, including subclasses.
pub fn format_str(rt: &mut Rt, value: Gc<Str>, spec: Gc<Str>) -> PyResult<Value> {
    let object = value.value(rt);
    if let Some(word) = compact_spec(object, spec, 0) {
        return format_compact(rt, object, word);
    }
    if string::len(spec) == 0 {
        let value = value.value(rt);
        let result = repr::to_str(rt, value)?;
        let text = Gc::<Str>::downcast(result).expect("str conversion returns str");
        // The format writer drops empty results, including a subclass from __str__.
        return Ok(if string::len(text) == 0 {
            rt.shared.get_mut().consts.empty_str
        } else {
            result
        });
    }
    let parsed = Spec::parse(rt, spec, "str", 115)?;
    if parsed.kind != 115 {
        return Err(parsed.unknown(rt, "str"));
    }
    if let Some(sign) = parsed.sign {
        return Err(rt.raise(
            Exc::ValueError,
            if sign == 32 {
                "Space not allowed in string format specifier"
            } else {
                "Sign not allowed in string format specifier"
            },
        ));
    }
    if parsed.coerce_zero {
        return Err(rt.raise(
            Exc::ValueError,
            "Negative zero coercion (z) not allowed in string format specifier",
        ));
    }
    if parsed.alternate {
        return Err(rt.raise(
            Exc::ValueError,
            "Alternate form (#) not allowed in string format specifier",
        ));
    }
    if parsed.align == Some(61) {
        return Err(rt.raise(
            Exc::ValueError,
            "'=' alignment not allowed in string format specifier",
        ));
    }
    let length = string::len(value);
    if parsed.width <= length && parsed.precision.is_none_or(|p| p >= length) {
        return Ok(if string::len(value) == 0 {
            rt.shared.get_mut().consts.empty_str
        } else {
            value.value(rt)
        });
    }
    let count = parsed.precision.map_or(length, |precision| precision.min(length));
    let padding = parsed.width.saturating_sub(count);
    if count + padding <= 1 {
        // The empty and one-character results are the shared strings.
        let text: Vec<u32> = string::code_points(value).take(count).collect();
        let text = pad(rt, text, &parsed, 60, 0)?;
        return string::from_code_points(rt, &text);
    }
    let left = match parsed.align {
        Some(62) => padding,
        Some(94) => padding / 2,
        _ => 0,
    };
    // The narrowest width and the ASCII flag for the kept points, as building from code
    // points would choose them.
    let maximum = if count == length && string::unit_width(value) == 1 {
        string::maximum_for(value)
    } else {
        string::code_points(value).take(count).max().unwrap_or(0)
    };
    let result = string::unfilled_allocation(rt, count + padding, maximum.max(parsed.fill))?;
    string::fill_point(result, 0, parsed.fill, left);
    string::copy_prefix_into(result, left, value, count);
    string::fill_point(result, left + count, parsed.fill, padding - left);
    Ok(result.value(rt))
}
