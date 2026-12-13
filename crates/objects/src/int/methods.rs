//! Integer and boolean method descriptors.

use abi::Value;
use num_bigint::{BigInt as Integer, Sign};

use super::{BigInt, from_big, from_i64, from_i128, subclass, to_big, to_exact};
use crate::call;
use crate::compare::RichOp;
use crate::container;
use crate::error::{ErrArg, Exc, PyResult};
use crate::layout::Gc;
use crate::names::Slot;
use crate::number::{self, BinOp, UnaryOp};
use crate::registry::BuiltinType;
use crate::repr;
use crate::runtime::Rt;
use crate::string::{self, Str};
use crate::tuple::{self, Tuple};
use crate::typeobj::{MethodDef, NativeFn, Type, TypeFlags};
use crate::{bytes, numeric, typeops};

fn int_new(rt: &mut Rt, cls: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let cls_type = Gc::<Type>::downcast(cls).expect("class receiver");
    let value = parse_new(rt, cls_type, args, kwnames)?;
    if cls_type.c_sizes.get().is_some()
        && let Some(hooks) = rt.capi_hooks()
    {
        return (hooks.new_c_long)(rt, cls_type, value);
    }
    subclass(rt, cls_type, value)
}

/// Parses the arguments to `int.__new__` into an exact integer before allocating a subtype.
pub fn parse_new(
    rt: &mut Rt,
    cls_type: Gc<Type>,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    if cls_type == rt.ty(BuiltinType::Bool) {
        return Err(rt.raise(
            Exc::TypeError,
            "int.__new__(bool) is not safe, use bool.__new__()",
        ));
    }
    if cls_type == rt.ty(BuiltinType::Int) && keyword_len(kwnames) == 0 && args.len() > 2 {
        // The vectorcall check CPython runs before Argument Clinic when there are no keywords.
        return Err(rt.raise(
            Exc::TypeError,
            format!("int expected at most 2 arguments, got {}", args.len()),
        ));
    }
    let bound = bind(rt, "int", ["x", "base"], 1, 2, 0, args, kwnames)?;
    let value = bound[0];
    let base = bound[1];
    if value.is_missing() && !base.is_missing() {
        return Err(rt.raise(Exc::TypeError, "int() missing string argument"));
    }
    let radix = if value.is_missing() {
        10
    } else {
        parse_base(rt, base)?
    };
    let result = if value.is_missing() {
        from_i64(rt, 0)?
    } else if base.is_missing()
        && (rt.type_of(value).slot(Slot::Int).is_some()
            || rt.type_of(value).slot(Slot::Index).is_some())
    {
        number::to_int(rt, value)?
    } else if let Some(text) = Gc::<Str>::downcast(value) {
        // Typical literals fit a stack buffer; longer texts are collected on the heap.
        let mut inline = [0_u32; 48];
        let length = string::len(text);
        let collected: Vec<u32>;
        let points: &[u32] = if length <= inline.len() {
            for (slot, point) in inline.iter_mut().zip(string::code_points(text)) {
                *slot = point;
            }
            &inline[..length]
        } else {
            collected = string::code_points(text).collect();
            &collected
        };
        parse_text(rt, value, points, radix)?
    } else if let Some(data) = bytes::as_vec(value) {
        if data.iter().any(|v| *v >= 128) {
            return invalid_literal(rt, value, radix);
        }
        let points: Vec<u32> = data.iter().map(|v| u32::from(*v)).collect();
        parse_text(rt, value, &points, radix)?
    } else if !base.is_missing() {
        return Err(rt.raise(
            Exc::TypeError,
            "int() can't convert non-string with explicit base",
        ));
    } else if crate::buffer::supports(rt, value)? {
        // Any other bytes-like object is parsed as the `bytes` copy of its contents (which
        // an invalid-literal error shows).
        let data = crate::buffer::to_vec(rt, value)?;
        let copy = bytes::from_bytes(rt, &data)?;
        if data.iter().any(|v| *v >= 128) {
            return invalid_literal(rt, copy, radix);
        }
        let points: Vec<u32> = data.iter().map(|v| u32::from(*v)).collect();
        parse_text(rt, copy, &points, radix)?
    } else {
        number::to_int(rt, value)?
    };
    to_exact(rt, result)
}

fn parse_base(rt: &mut Rt, base: Value) -> PyResult<u32> {
    if base.is_missing() {
        return Ok(10);
    }
    let base = number::index(rt, base)?;
    let Some(base) = super::to_i64(base) else {
        return Err(rt.raise(Exc::ValueError, "int() base must be >= 2 and <= 36, or 0"));
    };
    if base != 0 && !(2..=36).contains(&base) {
        return Err(rt.raise(Exc::ValueError, "int() base must be >= 2 and <= 36, or 0"));
    }
    Ok(base as u32)
}

fn parse_text(rt: &mut Rt, original: Value, points: &[u32], base: u32) -> PyResult<Value> {
    match super::parse(rt, points, base) {
        Err(_)
            if rt.pending_matches(Exc::ValueError)
                && matches!(
                    rt.pending_arg(),
                    ErrArg::Static("invalid literal for int()")
                ) =>
        {
            rt.clear_exception();
            invalid_literal(rt, original, base)
        }
        result => result,
    }
}

fn invalid_literal(rt: &mut Rt, original: Value, base: u32) -> PyResult<Value> {
    let original = if rt.has_type_flags(original, TypeFlags::BYTEARRAY_SUBCLASS) {
        bytes::from_bytes(rt, &bytes::as_vec(original).expect("bytearray storage"))?
    } else {
        original
    };
    let repr = repr::repr(rt, original)?;
    let repr = Gc::<Str>::downcast(repr).expect("repr is str");
    let text: String = string::code_points(repr)
        .take(200)
        .filter_map(char::from_u32)
        .collect();
    Err(rt.raise(
        Exc::ValueError,
        format!("invalid literal for int() with base {base}: {text}"),
    ))
}

fn bool_new(rt: &mut Rt, _cls: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    if keyword_len(kwnames) != 0 {
        return Err(rt.raise(Exc::TypeError, "bool() takes no keyword arguments"));
    }
    if args.len() > 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("bool expected at most 1 argument, got {}", args.len()),
        ));
    }
    args.first().map_or(Ok(Value::FALSE), |v| {
        number::truthy(rt, *v).map(Value::from_bool)
    })
}

/// Binds a small builtin signature to a stack array, retaining omitted values as MISSING.
///
/// Argument Clinic's checks and messages, in its order: too many arguments, too many
/// positional arguments, a missing required argument (the first `required` names), then an
/// unknown or duplicated keyword.
#[expect(
    clippy::too_many_arguments,
    reason = "a declarative signature: name, parameter names and three counts"
)]
pub fn bind<const N: usize>(
    rt: &mut Rt,
    name: &str,
    names: [&str; N],
    positional_only: usize,
    positional_max: usize,
    required: usize,
    args: &[Value],
    kwnames: Value,
) -> PyResult<[Value; N]> {
    let keywords = keyword_len(kwnames);
    let positional = args.len() - keywords;
    if args.len() > N {
        let plural = if N == 1 { "" } else { "s" };
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{name}() takes at most {N} argument{plural} ({} given)",
                args.len()
            ),
        ));
    }
    if positional > positional_max {
        let kind = if positional_max < N {
            "positional arguments"
        } else {
            "arguments"
        };
        return Err(rt.raise(
            Exc::TypeError,
            format!("{name}() takes at most {positional_max} {kind} ({positional} given)"),
        ));
    }
    let mut result = Value::padded::<N>(&args[..positional]);
    let keys = Gc::<Tuple>::downcast(kwnames);
    let keyword_slot = |index: usize| {
        let key = keys.map(|keys| tuple::item(keys, index));
        let key_text = key
            .and_then(Gc::<Str>::downcast)
            .map_or_else(String::new, |key| key.to_string());
        let slot = names
            .iter()
            .position(|name| *name == key_text)
            .filter(|&slot| slot >= positional_only);
        (key_text, slot)
    };
    for (slot, parameter) in names.iter().enumerate().take(required).skip(positional) {
        let named = (0..keywords).any(|index| keyword_slot(index).1 == Some(slot));
        if !named {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "{name}() missing required argument '{parameter}' (pos {})",
                    slot + 1
                ),
            ));
        }
    }
    if keys.is_some() {
        for index in 0..keywords {
            let (key_text, slot) = keyword_slot(index);
            let Some(slot) = slot else {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("{name}() got an unexpected keyword argument '{key_text}'"),
                ));
            };
            if !result[slot].is_missing() {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!(
                        "argument for {name}() given by name ('{key_text}') and position ({})",
                        slot + 1
                    ),
                ));
            }
            result[slot] = args[positional + index];
        }
    }
    Ok(result)
}

/// The number of vectorcall keyword names.
pub fn keyword_len(kwnames: Value) -> usize {
    Gc::<Tuple>::downcast(kwnames).map_or(0, tuple::len)
}

fn integer_pair(rt: &mut Rt, a: Value, b: Value) -> PyResult<Option<(Value, Value)>> {
    if !(b.is_int_or_bool() || super::python_object(b).is_some()) {
        return Ok(None);
    }
    let a = to_exact(rt, a)?;
    let b = to_exact(rt, b)?;
    Ok(Some((a, b)))
}

macro_rules! binary_methods {
    ($(($forward:ident, $reflected:ident, $op:ident)),* $(,)?) => {
        $(
            fn $forward(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
                match integer_pair(rt, this, other)? {
                    Some((a, b)) => numeric::binary(rt, BinOp::$op, a, b),
                    None => Ok(Value::NOT_IMPLEMENTED),
                }
            }
            fn $reflected(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
                match integer_pair(rt, this, other)? {
                    Some((a, b)) => numeric::binary(rt, BinOp::$op, b, a),
                    None => Ok(Value::NOT_IMPLEMENTED),
                }
            }
        )*
    };
}

binary_methods! {
    (add, radd, Add), (sub, rsub, Sub), (mul, rmul, Mul),
    (truediv, rtruediv, TrueDiv), (floordiv, rfloordiv, FloorDiv),
    (modulo, rmodulo, Mod), (divmod, rdivmod, DivMod),
    (lshift, rlshift, LShift), (rshift, rrshift, RShift),
    (and, rand, And), (or, ror, Or), (xor, rxor, Xor),
}

fn pow(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let Some((a, b)) = integer_pair(rt, this, args[0])? else {
        return Ok(Value::NOT_IMPLEMENTED);
    };
    if args.len() == 1 || args[1].is_none() {
        return numeric::binary(rt, BinOp::Pow, a, b);
    }
    let modulus = args[1];
    if !(modulus.is_int_or_bool() || super::python_object(modulus).is_some()) {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    let modulus = to_exact(rt, modulus)?;
    numeric::pow_mod(rt, a, b, modulus)
}

fn rpow(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    if !(args[0].is_int_or_bool() || super::python_object(args[0]).is_some()) {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    if args.len() == 1 {
        pow(rt, args[0], &[this])
    } else {
        pow(rt, args[0], &[this, args[1]])
    }
}

macro_rules! unary_methods {
    ($(($name:ident, $op:ident)),* $(,)?) => {
        $(fn $name(rt: &mut Rt, this: Value) -> PyResult<Value> {
            let this = if this.is_bool() { this } else { to_exact(rt, this)? };
            numeric::unary(rt, UnaryOp::$op, this)
        })*
    };
}

unary_methods! { (neg, Neg), (pos, Pos), (abs, Abs), (invert, Invert) }

macro_rules! comparison_methods {
    ($(($name:ident, $op:ident)),* $(,)?) => {
        $(fn $name(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
            match integer_pair(rt, this, other)? {
                Some((a, b)) => Ok(Value::from_bool(numeric::compare(a, b, RichOp::$op))),
                None => Ok(Value::NOT_IMPLEMENTED),
            }
        })*
    };
}

comparison_methods! { (eq, Eq), (ne, Ne), (lt, Lt), (le, Le), (gt, Gt), (ge, Ge) }

fn truth(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    let truth = match super::small(this) {
        Some(small) => small != 0,
        None => super::with_big(this, |number| number.sign() != Sign::NoSign),
    };
    Ok(Value::from_bool(truth))
}

fn repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    super::repr(rt, this)
}
fn bool_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    string::from_str(rt, if this.as_bool() { "True" } else { "False" })
}
fn hash(rt: &mut Rt, this: Value) -> PyResult<Value> {
    from_i64(rt, super::hash(this))
}
fn as_float(rt: &mut Rt, this: Value) -> PyResult<Value> {
    super::to_f64(rt, this).map(Value::from_f64)
}
fn identity(rt: &mut Rt, this: Value) -> PyResult<Value> {
    to_exact(rt, this)
}
fn getnewargs(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let value = to_exact(rt, this)?;
    tuple::from_slice(rt, &[value])
}

fn sizeof(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let inline = typeops::allocation_size(rt, this);
    let external =
        Gc::<BigInt>::downcast(this).map_or(0, |value| value.wide().map_or(0, super::digit_bytes));
    from_i128(rt, inline as i128 + external as i128)
}

fn one(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    from_i64(rt, 1)
}
fn zero(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    from_i64(rt, 0)
}
const fn is_integer(_rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(Value::TRUE)
}
fn format(rt: &mut Rt, this: Value, spec: Value) -> PyResult<Value> {
    let Some(spec) = Gc::<Str>::downcast(spec) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "__format__() argument must be str, not {}",
                rt.arg_type_name(spec)
            ),
        ));
    };
    super::format(rt, this, spec)
}
fn bit_length(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let bits = match super::small(this) {
        Some(small) => u64::from(128 - small.unsigned_abs().leading_zeros()),
        None => super::with_big(this, Integer::bits),
    };
    from_i64(rt, bits as i64)
}
fn bit_count(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let mut scratch = [0; 2];
    let count = if let Some((_, words)) = super::limbs(&this, &mut scratch) {
        let sum: u64 = words.iter().map(|v| u64::from(v.count_ones())).sum();
        core::hint::black_box(this);
        sum
    } else {
        super::with_big(this, |number| {
            number
                .iter_u64_digits()
                .map(|v| u64::from(v.count_ones()))
                .sum()
        })
    };
    from_i64(rt, count as i64)
}
fn ratio(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let numerator = to_exact(rt, this)?;
    let denominator = from_i64(rt, 1)?;
    tuple::from_slice(rt, &[numerator, denominator])
}
fn round(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let Some(&digits) = args.first().filter(|v| !v.is_none()) else {
        return to_exact(rt, this);
    };
    let digits = number::index(rt, digits)?;
    if !super::is_negative(digits) {
        return to_exact(rt, this);
    }
    let value = to_big(this);
    let Some(digits) = super::to_i64(digits) else {
        return from_i64(rt, 0);
    };
    let count = digits.unsigned_abs();
    if u128::from(count) * 3 > u128::from(value.bits()) + 3 {
        return from_i64(rt, 0);
    }
    let Ok(count) = u32::try_from(count) else {
        return from_i64(rt, 0);
    };
    let power = Integer::from(10).pow(count);
    let (mut quotient, remainder) = numeric::floor_divmod(&value, &power);
    let halfway = (&remainder << 1_usize).cmp(&power);
    if halfway.is_gt() || (halfway.is_eq() && quotient.bit(0)) {
        quotient += 1;
    }
    from_big(rt, quotient * power)
}

fn byteorder(rt: &mut Rt, method: &str, value: Value) -> PyResult<bool> {
    if value.is_missing() {
        return Ok(false);
    }
    let Some(text) = Gc::<Str>::downcast(value) else {
        let kind = if value.is_none() {
            "None".to_owned()
        } else {
            rt.type_name(value).to_string()
        };
        return Err(rt.raise(
            Exc::TypeError,
            format!("{method}() argument 'byteorder' must be str, not {kind}"),
        ));
    };
    let spelled = |word: &str| {
        string::len(text) == word.len()
            && string::code_points(text)
                .zip(word.bytes())
                .all(|(point, byte)| point == u32::from(byte))
    };
    if spelled("little") {
        Ok(true)
    } else if spelled("big") {
        Ok(false)
    } else {
        Err(rt.raise(
            Exc::ValueError,
            "byteorder must be either 'little' or 'big'",
        ))
    }
}

/// Writes `±digits` (little-endian limbs) into `out` as `out.len()` bytes, two's complement
/// when `negative`; the caller checked that the value fits.
fn write_limbs(negative: bool, digits: &[u64], little: bool, out: &mut [u8]) {
    let length = out.len();
    let mut carry = negative;
    for index in 0..length {
        let digit = digits.get(index / 8).copied().unwrap_or(0);
        let mut byte = (digit >> ((index % 8) * 8)) as u8;
        if negative {
            let sum = u16::from(!byte) + u16::from(carry);
            byte = sum as u8;
            carry = sum > 255;
        }
        out[if little { index } else { length - 1 - index }] = byte;
    }
}

/// The bits `int.to_bytes` needs for `±digits`: the magnitude's, one more for a sign bit when
/// `signed` (none for a negative power of two), and `None` for a negative unsigned value.
fn needed_bits(negative: bool, digits: &[u64], signed: bool) -> Option<u64> {
    let bits = digits.last().map_or(0, |&top| (digits.len() as u64 - 1) * 64 + u64::from(top.bit_width()));
    if negative && !signed {
        return None;
    }
    Some(if !signed || bits == 0 {
        bits
    } else if negative {
        let power_of_two = digits.iter().map(|digit| digit.count_ones()).sum::<u32>() == 1;
        bits + u64::from(!power_of_two)
    } else {
        bits + 1
    })
}

fn to_bytes(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let bound = bind(
        rt,
        "to_bytes",
        ["length", "byteorder", "signed"],
        0,
        2,
        0,
        args,
        kwnames,
    )?;
    let length = if bound[0].is_missing() {
        1
    } else {
        let length = number::index(rt, bound[0])?;
        let Some(length) = super::to_i64(length) else {
            return Err(rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C ssize_t",
            ));
        };
        length
    };
    if length < 0 {
        return Err(rt.raise(Exc::ValueError, "length cannot be negative"));
    }
    let little = byteorder(rt, "to_bytes", bound[1])?;
    let signed = !bound[2].is_missing() && number::truthy(rt, bound[2])?;
    // Values without an external digit buffer: straight from their limbs into the result.
    let mut scratch = [0; 2];
    if let Some((negative, digits)) = super::limbs(&this, &mut scratch) {
        let Some(needed) = needed_bits(negative, digits, signed) else {
            return Err(rt.raise(Exc::OverflowError, "can't convert negative int to unsigned"));
        };
        if needed > (length as u64).saturating_mul(8) {
            return Err(rt.raise(Exc::OverflowError, "int too big to convert"));
        }
        // `this` (the rooted receiver) keeps a borrowed magnitude alive across the allocation.
        return bytes::from_fn(rt, length as usize, |out| write_limbs(negative, digits, little, out));
    }
    super::with_big(this, |value| {
        let negative = value.sign() == Sign::Minus;
        if negative && !signed {
            return Err(rt.raise(Exc::OverflowError, "can't convert negative int to unsigned"));
        }
        let capacity = (length as u64).saturating_mul(8);
        let needed = if signed {
            if negative {
                value.bits() + u64::from(value.trailing_zeros() != Some(value.bits() - 1))
            } else if value.sign() == Sign::NoSign {
                0
            } else {
                value.bits() + 1
            }
        } else {
            value.bits()
        };
        if needed > capacity {
            return Err(rt.raise(Exc::OverflowError, "int too big to convert"));
        }
        let length = length as usize;
        let mut data = Vec::new();
        if data.try_reserve_exact(length).is_err() {
            return Err(rt.raise(Exc::MemoryError, ""));
        }
        data.resize(length, 0);
        let mut digits = value.iter_u64_digits();
        let mut digit = 0;
        let mut carry = negative;
        for index in 0..length {
            if index % 8 == 0 {
                digit = digits.next().unwrap_or(0);
            }
            let mut byte = (digit >> ((index % 8) * 8)) as u8;
            if negative {
                let sum = u16::from(!byte) + u16::from(carry);
                byte = sum as u8;
                carry = sum > 255;
            }
            data[if little { index } else { length - 1 - index }] = byte;
        }
        bytes::from_bytes(rt, &data)
    })
}

fn from_bytes(rt: &mut Rt, cls: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let bound = bind(
        rt,
        "from_bytes",
        ["bytes", "byteorder", "signed"],
        0,
        2,
        1,
        args,
        kwnames,
    )?;
    let little = byteorder(rt, "from_bytes", bound[1])?;
    let signed = !bound[2].is_missing() && number::truthy(rt, bound[2])?;
    let source = bound[0];
    if let Some(data) = Gc::<bytes::Bytes>::downcast(source)
        && Gc::<Type>::downcast(cls) == Some(rt.ty(BuiltinType::Int))
    {
        let data = bytes::as_bytes(&data);
        if data.len() < 16 || (signed && data.len() == 16) {
            return from_i128(rt, small_from_bytes(data, little, signed));
        }
        if data.len() <= 8 * super::MEDIUM_LIMBS {
            // Limbs straight from the bytes, the magnitude of a negative two's complement.
            let mut words = [0_u64; super::MEDIUM_LIMBS];
            let words = &mut words[..data.len().div_ceil(8)];
            for (index, &byte) in data.iter().enumerate() {
                let position = if little { index } else { data.len() - 1 - index };
                words[position / 8] |= u64::from(byte) << ((position % 8) * 8);
            }
            let negative = signed && data[if little { data.len() - 1 } else { 0 }] & 0x80 != 0;
            if negative {
                let bits = data.len() * 8;
                let mut carry = true;
                for (index, word) in words.iter_mut().enumerate() {
                    let live = (bits - index * 64).min(64);
                    let mask = if live == 64 { u64::MAX } else { (1 << live) - 1 };
                    let (sum, overflow) = (!*word & mask).overflowing_add(u64::from(carry));
                    *word = sum & mask;
                    carry = overflow || (live < 64 && sum >> live != 0);
                }
            }
            return super::from_limbs::<false>(rt, rt.ty(BuiltinType::Int), negative, words);
        }
    }
    let data = if let Some(data) = bytes::as_vec(source) {
        data
    } else if let Some(result) = call::call_slot(rt, Slot::Bytes, source, &[])? {
        if !rt.has_type_flags(result, TypeFlags::BYTES_SUBCLASS) {
            return Err(typeops::bad_result(
                rt,
                source,
                "__bytes__",
                "a bytes",
                result,
            ));
        }
        bytes::as_vec(result).expect("bytes result")
    } else if crate::buffer::supports(rt, source)? {
        // Any other buffer exporter, `__buffer__` classes included (`PyObject_Bytes`).
        crate::buffer::to_vec(rt, source)?
    } else {
        if source.is_int_or_bool()
            || source.is_bigint()
            || Gc::<Str>::downcast(source).is_some()
            || (rt.type_of(source).slot(Slot::Iter).is_none()
                && rt.type_of(source).slot(Slot::GetItem).is_none())
        {
            return Err(rt.raise(
                Exc::TypeError,
                format!("cannot convert '{}' object to bytes", rt.type_name(source)),
            ));
        }
        let iterator = container::iter(rt, source)?;
        let mut data = Vec::new();
        while let Some(item) = container::next(rt, iterator)? {
            let item = number::index(rt, item)?;
            let Some(item) = super::to_i64(item).filter(|v| (0..=255).contains(v)) else {
                return Err(rt.raise(Exc::ValueError, "bytes must be in range(0, 256)"));
            };
            data.push(item as u8);
        }
        data
    };
    let value = match (little, signed) {
        (true, true) => Integer::from_signed_bytes_le(&data),
        (false, true) => Integer::from_signed_bytes_be(&data),
        (true, false) => Integer::from_bytes_le(Sign::Plus, &data),
        (false, false) => Integer::from_bytes_be(Sign::Plus, &data),
    };
    let result = from_big(rt, value)?;
    if Gc::<Type>::downcast(cls) == Some(rt.ty(BuiltinType::Int)) {
        Ok(result)
    } else {
        call::call(rt, cls, &[result], Value::NONE)
    }
}

/// `int.from_bytes` of at most 16 bytes (15 unsigned: a 128-bit unsigned value need not fit
/// an `i128`).
fn small_from_bytes(data: &[u8], little: bool, signed: bool) -> i128 {
    let mut word = [0_u8; 16];
    for (index, byte) in data.iter().enumerate() {
        word[if little {
            index
        } else {
            data.len() - 1 - index
        }] = *byte;
    }
    let value = u128::from_le_bytes(word);
    let bits = data.len() as u32 * 8;
    if signed && bits != 0 && bits < 128 {
        let shift = 128 - bits;
        ((value << shift) as i128) >> shift
    } else {
        value as i128
    }
}
pub(super) static INT_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(int_new)),
    MethodDef::method("__repr__", NativeFn::NoArgs(repr)),
    MethodDef::method("__hash__", NativeFn::NoArgs(hash)),
    MethodDef::method("__getnewargs__", NativeFn::NoArgs(getnewargs)),
    MethodDef::method("__sizeof__", NativeFn::NoArgs(sizeof)),
    MethodDef::method("__bool__", NativeFn::NoArgs(truth)),
    MethodDef::method("__format__", NativeFn::OneArg(format)),
    MethodDef::method("__int__", NativeFn::NoArgs(identity)),
    MethodDef::method("__index__", NativeFn::NoArgs(identity)),
    MethodDef::method("__float__", NativeFn::NoArgs(as_float)),
    MethodDef::method("__trunc__", NativeFn::NoArgs(identity)),
    MethodDef::method("__floor__", NativeFn::NoArgs(identity)),
    MethodDef::method("__ceil__", NativeFn::NoArgs(identity)),
    MethodDef::method(
        "__round__",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: round,
        },
    ),
    MethodDef::method("bit_length", NativeFn::NoArgs(bit_length))
        .as_intrinsic(crate::Intrinsic::BitLength),
    MethodDef::method("bit_count", NativeFn::NoArgs(bit_count))
        .as_intrinsic(crate::Intrinsic::BitCount),
    MethodDef::method("as_integer_ratio", NativeFn::NoArgs(ratio)),
    MethodDef::method("is_integer", NativeFn::NoArgs(is_integer))
        .as_intrinsic(crate::Intrinsic::IntIsInteger),
    MethodDef::method("conjugate", NativeFn::NoArgs(identity)),
    MethodDef::method("to_bytes", NativeFn::Keywords(to_bytes)),
    MethodDef::class_method("from_bytes", NativeFn::Keywords(from_bytes)),
    MethodDef::getter("real", identity),
    MethodDef::getter("imag", zero),
    MethodDef::getter("numerator", identity),
    MethodDef::getter("denominator", one),
    MethodDef::method("__pos__", NativeFn::NoArgs(pos)),
    MethodDef::method("__neg__", NativeFn::NoArgs(neg)),
    MethodDef::method("__abs__", NativeFn::NoArgs(abs)),
    MethodDef::method("__invert__", NativeFn::NoArgs(invert)),
    MethodDef::method("__eq__", NativeFn::OneArg(eq)),
    MethodDef::method("__ne__", NativeFn::OneArg(ne)),
    MethodDef::method("__lt__", NativeFn::OneArg(lt)),
    MethodDef::method("__le__", NativeFn::OneArg(le)),
    MethodDef::method("__gt__", NativeFn::OneArg(gt)),
    MethodDef::method("__ge__", NativeFn::OneArg(ge)),
    MethodDef::method("__add__", NativeFn::OneArg(add)),
    MethodDef::method("__radd__", NativeFn::OneArg(radd)),
    MethodDef::method("__sub__", NativeFn::OneArg(sub)),
    MethodDef::method("__rsub__", NativeFn::OneArg(rsub)),
    MethodDef::method("__mul__", NativeFn::OneArg(mul)),
    MethodDef::method("__rmul__", NativeFn::OneArg(rmul)),
    MethodDef::method("__truediv__", NativeFn::OneArg(truediv)),
    MethodDef::method("__rtruediv__", NativeFn::OneArg(rtruediv)),
    MethodDef::method("__floordiv__", NativeFn::OneArg(floordiv)),
    MethodDef::method("__rfloordiv__", NativeFn::OneArg(rfloordiv)),
    MethodDef::method("__mod__", NativeFn::OneArg(modulo)),
    MethodDef::method("__rmod__", NativeFn::OneArg(rmodulo)),
    MethodDef::method("__divmod__", NativeFn::OneArg(divmod)),
    MethodDef::method("__rdivmod__", NativeFn::OneArg(rdivmod)),
    MethodDef::method(
        "__pow__",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: pow,
        },
    ),
    MethodDef::method(
        "__rpow__",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: rpow,
        },
    ),
    MethodDef::method("__lshift__", NativeFn::OneArg(lshift)),
    MethodDef::method("__rlshift__", NativeFn::OneArg(rlshift)),
    MethodDef::method("__rshift__", NativeFn::OneArg(rshift)),
    MethodDef::method("__rrshift__", NativeFn::OneArg(rrshift)),
    MethodDef::method("__and__", NativeFn::OneArg(and)),
    MethodDef::method("__rand__", NativeFn::OneArg(rand)),
    MethodDef::method("__or__", NativeFn::OneArg(or)),
    MethodDef::method("__ror__", NativeFn::OneArg(ror)),
    MethodDef::method("__xor__", NativeFn::OneArg(xor)),
    MethodDef::method("__rxor__", NativeFn::OneArg(rxor)),
];

pub(super) static BOOL_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(bool_new)),
    MethodDef::method("__repr__", NativeFn::NoArgs(bool_repr)),
    MethodDef::method("__invert__", NativeFn::NoArgs(invert)),
    MethodDef::method("__and__", NativeFn::OneArg(bool_and)),
    MethodDef::method("__rand__", NativeFn::OneArg(bool_and)),
    MethodDef::method("__or__", NativeFn::OneArg(bool_or)),
    MethodDef::method("__ror__", NativeFn::OneArg(bool_or)),
    MethodDef::method("__xor__", NativeFn::OneArg(bool_xor)),
    MethodDef::method("__rxor__", NativeFn::OneArg(bool_xor)),
];

fn bool_and(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    if other.is_bool() {
        Ok(Value::from_bool(this.as_bool() & other.as_bool()))
    } else {
        and(rt, this, other)
    }
}
fn bool_or(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    if other.is_bool() {
        Ok(Value::from_bool(this.as_bool() | other.as_bool()))
    } else {
        or(rt, this, other)
    }
}
fn bool_xor(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    if other.is_bool() {
        Ok(Value::from_bool(this.as_bool() ^ other.as_bool()))
    } else {
        xor(rt, this, other)
    }
}
