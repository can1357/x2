//! Binary64 Python floats, their text conversions and numeric methods.

use abi::{ObjKind, Value};
use num_bigint::{BigInt as Integer, Sign};

use crate::call;
use crate::compare::RichOp;
use crate::error::{ErrArg, Exc, PyResult};
use crate::instance::Instance;
use crate::layout::Gc;
use crate::names::Slot;
use crate::number::{self, BinOp};
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::string::{self, Str};
use crate::typeobj::{InstanceLayout, MethodDef, NativeFn, Type, TypeFlags};
use crate::{bytes, complex, format as formatting, halfpow, int, numeric, tuple};

/// Installs the one-field float subclass layout and float methods.
pub fn init(rt: &mut Rt) -> PyResult<()> {
    rt.set_builtin_layout(
        BuiltinType::Float,
        InstanceLayout {
            fields: 1,
            basic_size: size_of::<Instance>() as u32,
            ..InstanceLayout::family(ObjKind::Instance)
        },
    );
    rt.set_builtin_methods(BuiltinType::Float, FLOAT_METHODS);
    Ok(())
}

/// The stored binary64 of any float instance, including subclasses.
pub fn value_of(rt: &Rt, number: Value) -> f64 {
    if number.is_float() {
        number.as_f64()
    } else {
        rt.fields(number)
            .expect("float subclass storage")
            .get(0)
            .as_f64()
    }
}

/// Extracts a float payload, returning None for non-float values.
pub fn value(rt: &Rt, number: Value) -> Option<f64> {
    (number.is_float() || rt.has_type_flags(number, TypeFlags::FLOAT_SUBCLASS))
        .then(|| value_of(rt, number))
}

/// Where `bisect_left` (or, with `right`, `bisect_right`) inserts the float `item` into the
/// sorted `items`, when every item the search probes is an exact float or an immediate int.
///
/// `None` when a probe meets anything else: the caller's generic search decides (and runs
/// whatever comparison Python defines). The probes are the textbook ones (`(lo + hi) // 2`),
/// so unsorted input lands where CPython's search puts it.
#[inline]
pub fn bisect(items: &[Value], item: f64, right: bool) -> Option<usize> {
    bisect_floats(items, item, right).or_else(|| bisect_numbers(items, item, right))
}

/// [`bisect`] when every item the search probes is an exact float; `None` otherwise.
#[inline]
pub fn bisect_floats(items: &[Value], item: f64, right: bool) -> Option<usize> {
    if right {
        bisect_side::<true, false>(items, item)
    } else {
        bisect_side::<false, false>(items, item)
    }
}

/// [`bisect`] of a table whose probes met an int: the same probes again, ints included.
#[cold]
#[inline(never)]
pub fn bisect_numbers(items: &[Value], item: f64, right: bool) -> Option<usize> {
    if right {
        bisect_side::<true, true>(items, item)
    } else {
        bisect_side::<false, true>(items, item)
    }
}

/// [`bisect`] for one side, probing floats and (with `INTS`) immediate ints. The probes of a
/// float table stay without the int test.
#[inline(always)]
fn bisect_side<const RIGHT: bool, const INTS: bool>(items: &[Value], item: f64) -> Option<usize> {
    // Equal and unordered items keep CPython's tests: the strict `<` of `bisect_left`, and
    // the negated `<` (not `>=`) of `bisect_right`, which is true for a NaN.
    #[expect(
        clippy::neg_cmp_op_on_partial_ord,
        reason = "`bisect_right` tests `not item < element`, which is true for a NaN"
    )]
    // An immediate int (at most 47 bits) converts to the float that equals it, so the float
    // comparison is Python's exact one between an int and a float.
    let advances = |element: Value| {
        let element = if element.is_float() {
            element.as_f64()
        } else if INTS && element.is_int() {
            element.as_int() as f64
        } else {
            return None;
        };
        Some(if RIGHT {
            !(item < element)
        } else {
            element < item
        })
    };
    bisect_by(items, advances)
}

/// Where the textbook bisection loop over `items` ends, probing exactly its midpoints
/// (`(lo + hi) // 2`), without a branch on the comparisons' outcomes. `advances(element)` says
/// whether the search continues right of a probed item; `None` gives the whole search up.
///
/// An interval of `s` items has `s + 1` insertion points, and a probe keeps at least half of
/// them (rounded down) and at most half (rounded up). So over `n` items the first
/// `floor(log2(n + 1))` probes always find `lo < hi`, and at most one more follows, on some
/// paths only (none when `n + 1` is a power of two). The sure probes run unconditionally and
/// the last one selects nothing once the bounds have met: the trip count does not depend on
/// the item (a table of four takes two or three probes, which an exit on `lo < hi`
/// mispredicts), and the selections are conditional moves on every target. The items probed
/// are the textbook loop's, so `advances` sees no other item and unsorted input lands where
/// that loop puts it.
#[inline(always)]
pub fn bisect_by<T: Copy>(items: &[T], advances: impl Fn(T) -> Option<bool>) -> Option<usize> {
    // Sized items keep `len` (and so `len + 1` and `lo + hi`) at most `isize::MAX`.
    const { assert!(size_of::<T>() != 0) };
    let len = items.len();
    let points = len + 1;
    let (mut lo, mut hi) = (0, len);
    let mut sure = points.ilog2();
    while sure != 0 {
        debug_assert!(lo < hi);
        let mid = (lo + hi) / 2;
        // SAFETY: a sure probe has `lo < hi <= len` (above), so `mid < len`.
        let advance = advances(unsafe { *items.get_unchecked(mid) })?;
        lo = core::hint::select_unpredictable(advance, mid + 1, lo);
        hi = core::hint::select_unpredictable(advance, hi, mid);
        sure -= 1;
    }
    if !points.is_power_of_two() {
        // The probe some paths still need; where the bounds have met it reads an item an
        // earlier probe accepted (the one at `hi`, or the last) and changes nothing.
        let mid = (lo + hi) / 2;
        let live = lo < hi;
        // SAFETY: `points >= 3` here, so `len >= 2` and the clamped index is in bounds.
        let advance = advances(unsafe { *items.get_unchecked(mid.min(len - 1)) })?;
        lo = core::hint::select_unpredictable(live & advance, mid + 1, lo);
    }
    Some(lo)
}

fn construct(rt: &mut Rt, cls: Value, number: f64) -> PyResult<Value> {
    let cls = Gc::<Type>::downcast(cls).expect("class receiver");
    new_subclass(rt, cls, number)
}

/// An instance of `ty` (`float` or a float subclass) storing `number`: the float itself for
/// `float`, else a new instance whose stored value [`value_of`] reads.
pub fn new_subclass(rt: &mut Rt, cls: Gc<Type>, number: f64) -> PyResult<Value> {
    if cls == rt.ty(BuiltinType::Float) {
        return Ok(Value::from_f64(number));
    }
    let object = rt.alloc::<Instance>(cls, size_of::<Instance>())?;
    object.fields().set(rt, 0, Value::from_f64(number));
    Ok(object.value(rt))
}

/// Passes CPython's shortest-round-trip spelling to `emit`, without allocating.
pub fn with_repr<T>(number: f64, emit: impl FnOnce(&str) -> T) -> T {
    if !number.is_finite() {
        return emit(if number.is_nan() {
            "nan"
        } else if number.is_sign_negative() {
            "-inf"
        } else {
            "inf"
        });
    }
    let mut buffer = zmij::Buffer::new();
    let raw = buffer.format_finite(number);
    // zmij writes positional notation for decimal exponents -5 to 15, which covers the range
    // `repr` uses it for, with the `.0` of whole numbers and of signed zero (ADR 0168).
    if number == 0.0 || (1e-4..1e16).contains(&number.abs()) {
        return emit(raw);
    }
    let mut adjusted = [0_u8; 32];
    emit(adjust_repr(raw, &mut adjusted))
}

/// Repositions the shortest digits and normalizes the exponent. Binary64 has at most
/// 17 significant digits; the longer of the possible fixed/scientific results fits in 32.
fn adjust_repr<'a>(raw: &str, out: &'a mut [u8; 32]) -> &'a str {
    const ZEROS: &[u8; 24] = &[b'0'; 24];
    let (negative, magnitude) = raw.strip_prefix('-').map_or((false, raw), |m| (true, m));
    let (mantissa, exponent) = magnitude.split_once('e').map_or((magnitude, 0), |(m, e)| {
        (m, e.parse::<i32>().expect("a decimal exponent"))
    });
    let point = mantissa.find('.').unwrap_or(mantissa.len()) as i32;
    // A formatted binary64 fits in 24 bytes, even with positional zeros.
    let mut digits = [0_u8; 24];
    let mut n = 0;
    let mut leading = 0;
    for c in mantissa.bytes().filter(|&c| c != b'.') {
        if n == 0 && c == b'0' {
            leading += 1;
        } else {
            digits[n] = c;
            n += 1;
        }
    }
    while n > 1 && digits[n - 1] == b'0' {
        n -= 1;
    }
    let scientific = exponent + point - leading - 1;
    let digits = &digits[..n];
    let mut at = 0;
    let mut put = |bytes: &[u8]| {
        out[at..at + bytes.len()].copy_from_slice(bytes);
        at += bytes.len();
    };
    if negative {
        put(b"-");
    }
    if !(-4..16).contains(&scientific) {
        // `{first}.{rest}e{scientific:+03}`, without the point when there is no rest.
        put(&digits[..1]);
        if n > 1 {
            put(b".");
            put(&digits[1..]);
        }
        put(if scientific < 0 { b"e-" } else { b"e+" });
        let power = scientific.unsigned_abs();
        if power >= 100 {
            put(&[b'0' + (power / 100) as u8]);
        }
        put(&[b'0' + (power / 10 % 10) as u8, b'0' + (power % 10) as u8]);
    } else if scientific < 0 {
        put(b"0.");
        put(&ZEROS[..(-scientific - 1) as usize]);
        put(digits);
    } else {
        let point = scientific as usize + 1;
        if point >= n {
            put(digits);
            put(&ZEROS[..point - n]);
            put(b".0");
        } else {
            put(&digits[..point]);
            put(b".");
            put(&digits[point..]);
        }
    }
    let len = at;
    // SAFETY: only ASCII signs, digits, points and exponent markers were written.
    unsafe { core::str::from_utf8_unchecked(&out[..len]) }
}

/// CPython's shortest-round-trip spelling with its fixed/scientific cutoff rules.
pub fn repr_text(number: f64) -> String {
    with_repr(number, str::to_owned)
}

/// Constructs a Python string containing the float's representation.
pub fn repr(rt: &mut Rt, number: f64) -> PyResult<Value> {
    with_repr(number, |text| string::from_str(rt, text))
}

/// Delegates the float mini-language to the formatting package.
pub fn format(rt: &mut Rt, number: f64, spec: Gc<Str>) -> PyResult<Value> {
    formatting::format_float(rt, number, spec)
}

/// Hashes a float consistently with every equal integer.
pub fn hash(number: f64) -> i64 {
    if number.is_nan() {
        return 0;
    }
    if number.is_infinite() {
        return if number.is_sign_negative() {
            -314159
        } else {
            314159
        };
    }
    let bits = number.to_bits();
    let exponent_bits = ((bits >> 52) & 0x7ff) as i32;
    let mut significand = bits & ((1_u64 << 52) - 1);
    let exponent = if exponent_bits == 0 {
        -1074
    } else {
        significand |= 1_u64 << 52;
        exponent_bits - 1075
    };
    let rotation = exponent.rem_euclid(61) as u32;
    let modulus = (1_u64 << 61) - 1;
    let hash = ((u128::from(significand) << rotation) % u128::from(modulus)) as i64;
    let hash = if number.is_sign_negative() {
        -hash
    } else {
        hash
    };
    if hash == -1 { -2 } else { hash }
}

/// Truncates a binary64 to a canonical int, with Python's infinity/NaN errors.
pub fn to_int(rt: &mut Rt, number: f64) -> PyResult<Value> {
    if number.is_infinite() {
        return Err(rt.raise(
            Exc::OverflowError,
            "cannot convert float infinity to integer",
        ));
    }
    if number.is_nan() {
        return Err(rt.raise(Exc::ValueError, "cannot convert float NaN to integer"));
    }
    if (Value::INT_MIN as f64..=Value::INT_MAX as f64).contains(&number) {
        return int::from_i64(rt, number as i64);
    }
    int::from_big(rt, int::truncated_float(number))
}

/// Exact numerator and positive denominator of a finite binary64.
pub fn ratio(number: f64) -> (Integer, Integer) {
    if number == 0.0 {
        return (Integer::from(0), Integer::from(1));
    }
    let bits = number.to_bits();
    let exponent_bits = ((bits >> 52) & 0x7ff) as i32;
    let mut significand = bits & ((1_u64 << 52) - 1);
    let mut exponent = if exponent_bits == 0 {
        -1074
    } else {
        significand |= 1_u64 << 52;
        exponent_bits - 1075
    };
    let zeros = significand.trailing_zeros();
    significand >>= zeros;
    exponent += zeros as i32;
    let mut numerator = Integer::from(significand);
    let denominator = if exponent < 0 {
        Integer::from(1) << (-exponent) as usize
    } else {
        numerator <<= exponent as usize;
        Integer::from(1)
    };
    if number.is_sign_negative() {
        numerator = -numerator;
    }
    (numerator, denominator)
}

/// Python's floating arithmetic, including divmod and negative fractional powers.
pub fn binary(rt: &mut Rt, op: BinOp, a: f64, b: f64) -> PyResult<Value> {
    let result = match op {
        BinOp::Add => a + b,
        BinOp::Sub => a - b,
        BinOp::Mul => a * b,
        BinOp::TrueDiv => {
            if b == 0.0 {
                return Err(rt.raise(Exc::ZeroDivisionError, "division by zero"));
            }
            a / b
        }
        BinOp::FloorDiv | BinOp::Mod | BinOp::DivMod => {
            if b == 0.0 {
                return Err(rt.raise(Exc::ZeroDivisionError, "division by zero"));
            }
            let (quotient, remainder) = divmod(a, b);
            if op == BinOp::DivMod {
                return tuple::from_slice(
                    rt,
                    &[Value::from_f64(quotient), Value::from_f64(remainder)],
                );
            }
            if op == BinOp::Mod {
                remainder
            } else {
                quotient
            }
        }
        BinOp::Pow => return power(rt, a, b),
        _ => {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "unsupported operand type(s) for {}: 'float' and 'float'",
                    op.symbol()
                ),
            ));
        }
    };
    Ok(Value::from_f64(result))
}

/// Python's floating floor quotient and remainder. The caller must reject a zero divisor.
#[inline]
pub fn divmod(a: f64, b: f64) -> (f64, f64) {
    let mut remainder = a % b;
    let mut quotient = (a - remainder) / b;
    // Ordered comparisons, as in CPython's `float_divmod`: a NaN remainder is never adjusted,
    // so it keeps the NaN `fmod` produced instead of picking up `b`'s sign bit.
    if remainder == 0.0 {
        remainder = 0.0_f64.copysign(b);
    } else if (b < 0.0) != (remainder < 0.0) {
        remainder += b;
        quotient -= 1.0;
    }
    let floor = if quotient == 0.0 {
        0.0_f64.copysign(a / b)
    } else {
        let floor = quotient.floor();
        if quotient - floor > 0.5 {
            floor + 1.0
        } else {
            floor
        }
    };
    (floor, remainder)
}

/// `a ** b` for a positive finite `a` and a finite `b`, before `float.__pow__`'s range
/// check: correctly rounded for a half-integer `b` and a base in its range (ADR 0160,
/// [`halfpow`]), else the C library's `pow`.
#[inline]
pub fn positive_power(a: f64, b: f64) -> f64 {
    if let Some(n) = halfpow::twice(b) {
        let (low, high) = halfpow::base_range(n);
        if a >= low && a <= high {
            return halfpow::half_power(a, n);
        }
    }
    a.powf(b)
}

fn power(rt: &mut Rt, a: f64, b: f64) -> PyResult<Value> {
    if b == 0.0 || a == 1.0 {
        return Ok(Value::from_f64(1.0));
    }
    if a.is_nan() {
        return Ok(Value::from_f64(a));
    }
    if b.is_nan() {
        return Ok(Value::from_f64(b));
    }
    if b.is_infinite() {
        let magnitude = a.abs();
        let result = if magnitude == 1.0 {
            1.0
        } else if (magnitude > 1.0) == b.is_sign_positive() {
            f64::INFINITY
        } else {
            0.0
        };
        return Ok(Value::from_f64(result));
    }
    let odd = b.fract() == 0.0 && b.abs() % 2.0 == 1.0;
    if a.is_infinite() {
        let result = if b > 0.0 { f64::INFINITY } else { 0.0 };
        return Ok(Value::from_f64(if a.is_sign_negative() && odd {
            -result
        } else {
            result
        }));
    }
    if a == 0.0 {
        if b < 0.0 {
            return Err(rt.raise(Exc::ZeroDivisionError, "zero to a negative power"));
        }
        return Ok(Value::from_f64(if a.is_sign_negative() && odd {
            -0.0
        } else {
            0.0
        }));
    }
    if a < 0.0 && b.fract() != 0.0 {
        return complex::binary(rt, BinOp::Pow, (a, 0.0), (b, 0.0));
    }
    let result = positive_power(a.abs(), b);
    if result.is_infinite() {
        // `strerror(ERANGE)` of the C library, which CPython's message comes from.
        let message = string::from_str(
            rt,
            if cfg!(target_os = "linux") {
                "Numerical result out of range"
            } else {
                "Result too large"
            },
        )?;
        let errno = int::from_i64(rt, 34)?;
        let args = tuple::from_slice(rt, &[errno, message])?;
        return Err(rt.raise(Exc::OverflowError, ErrArg::Args(args)));
    }
    Ok(Value::from_f64(if a < 0.0 && odd {
        -result
    } else {
        result
    }))
}

fn float_new(rt: &mut Rt, cls: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let keywords = int::keyword_len(kwnames);
    if keywords != 0 {
        // CPython rejects keywords only when `float.__init__` would see them too: a subclass
        // with its own `__init__` takes them there.
        let float_type = rt.ty(BuiltinType::Float);
        let ty = Gc::<Type>::downcast(cls).unwrap_or(float_type);
        if ty == float_type || ty.slot(Slot::Init) == float_type.slot(Slot::Init) {
            return Err(rt.raise(Exc::TypeError, "float() takes no keyword arguments"));
        }
    }
    let args = &args[..args.len() - keywords];
    if args.len() > 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("float expected at most 1 argument, got {}", args.len()),
        ));
    }
    let number = if let Some(&arg) = args.first() {
        if rt.type_of(arg).slot(Slot::Float).is_some()
            || rt.type_of(arg).slot(Slot::Index).is_some()
        {
            number::to_float(rt, arg)?.as_f64()
        } else if let Some(text) = Gc::<Str>::downcast(arg) {
            parse(rt, arg, &string::code_points(text).collect::<Vec<_>>())?
        } else if let Some(data) = bytes::as_vec(arg) {
            let points: Vec<u32> = data.into_iter().map(u32::from).collect();
            if points.iter().any(|cp| *cp >= 128) {
                return parse_error(rt, arg);
            }
            parse(rt, arg, &points)?
        } else if crate::buffer::supports(rt, arg)? {
            // Any other bytes-like object (`memoryview`, `array.array`) is parsed from a copy.
            let data = crate::buffer::to_vec(rt, arg)?;
            let points: Vec<u32> = data.into_iter().map(u32::from).collect();
            if points.iter().any(|cp| *cp >= 128) {
                return parse_error(rt, arg);
            }
            parse(rt, arg, &points)?
        } else {
            number::to_float(rt, arg)?.as_f64()
        }
    } else {
        0.0
    };
    construct(rt, cls, number)
}

/// Parses Python decimal float text with Unicode decimal digits and valid underscores.
pub fn parse(rt: &mut Rt, original: Value, points: &[u32]) -> PyResult<f64> {
    let start = points
        .iter()
        .position(|cp| !int::numeric_space(*cp))
        .unwrap_or(points.len());
    let end = points
        .iter()
        .rposition(|cp| !int::numeric_space(*cp))
        .map_or(start, |i| i + 1);
    let mut text = String::with_capacity(end - start);
    for &cp in &points[start..end] {
        if let Some(digit) = unicode::decimal(cp) {
            text.push(char::from(b'0' + digit));
        } else if cp < 128 {
            text.push(cp as u8 as char);
        } else {
            return parse_error(rt, original);
        }
    }
    let lower = text.to_ascii_lowercase();
    let (negative, unsigned) = if let Some(rest) = lower.strip_prefix('-') {
        (true, rest)
    } else {
        (false, lower.strip_prefix('+').unwrap_or(&lower))
    };
    if matches!(unsigned, "inf" | "infinity" | "nan") {
        let number = if unsigned == "nan" {
            f64::NAN
        } else {
            f64::INFINITY
        };
        return Ok(if negative { -number } else { number });
    }
    let data = text.as_bytes();
    let mut normalized = String::with_capacity(text.len());
    for (index, &byte) in data.iter().enumerate() {
        if byte == b'_' {
            if index == 0
                || index + 1 == data.len()
                || !data[index - 1].is_ascii_digit()
                || !data[index + 1].is_ascii_digit()
            {
                return parse_error(rt, original);
            }
        } else {
            normalized.push(char::from(byte));
        }
    }
    let digits = normalized.as_bytes();
    let mut index = usize::from(matches!(digits.first(), Some(b'+' | b'-')));
    let mut count = 0;
    while index < digits.len() && digits[index].is_ascii_digit() {
        count += 1;
        index += 1;
    }
    if digits.get(index) == Some(&b'.') {
        index += 1;
        while index < digits.len() && digits[index].is_ascii_digit() {
            count += 1;
            index += 1;
        }
    }
    if count == 0 {
        return parse_error(rt, original);
    }
    if matches!(digits.get(index), Some(b'e' | b'E')) {
        index += 1;
        if matches!(digits.get(index), Some(b'+' | b'-')) {
            index += 1;
        }
        let start = index;
        while index < digits.len() && digits[index].is_ascii_digit() {
            index += 1;
        }
        if index == start {
            return parse_error(rt, original);
        }
    }
    if index != digits.len() {
        return parse_error(rt, original);
    }
    normalized
        .parse::<f64>()
        .map_err(|_| rt.raise(Exc::ValueError, "could not convert string to float"))
}

fn parse_error<T>(rt: &mut Rt, original: Value) -> PyResult<T> {
    let repr = crate::repr::repr(rt, original)?;
    let repr = Gc::<Str>::downcast(repr).expect("repr is str");
    Err(rt.raise(
        Exc::ValueError,
        format!("could not convert string to float: {}", *repr),
    ))
}

fn repr_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let number = value_of(rt, this);
    repr(rt, number)
}
fn hash_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let hash = hash(value_of(rt, this));
    int::from_i64(rt, hash)
}
fn bool_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(value_of(rt, this) != 0.0))
}
fn int_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let number = value_of(rt, this);
    to_int(rt, number)
}
fn identity(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_f64(value_of(rt, this)))
}
const fn imag(_rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(Value::from_f64(0.0))
}
fn neg(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_f64(-value_of(rt, this)))
}
fn abs(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_f64(value_of(rt, this).abs()))
}
fn is_integer(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let n = value_of(rt, this);
    Ok(Value::from_bool(n.is_finite() && n.fract() == 0.0))
}
fn floor(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let number = value_of(rt, this).floor();
    to_int(rt, number)
}
fn ceil(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let number = value_of(rt, this).ceil();
    to_int(rt, number)
}
fn ratio_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let number = value_of(rt, this);
    if number.is_infinite() {
        return Err(rt.raise(
            Exc::OverflowError,
            "cannot convert Infinity to integer ratio",
        ));
    }
    if number.is_nan() {
        return Err(rt.raise(Exc::ValueError, "cannot convert NaN to integer ratio"));
    }
    let (a, b) = ratio(number);
    let a = int::from_big(rt, a)?;
    let b = int::from_big(rt, b)?;
    tuple::from_slice(rt, &[a, b])
}
fn format_method(rt: &mut Rt, this: Value, spec: Value) -> PyResult<Value> {
    let Some(spec) = Gc::<Str>::downcast(spec) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "__format__() argument must be str, not {}",
                rt.arg_type_name(spec)
            ),
        ));
    };
    // An empty spec is `str(self)`, honouring a subclass's `__str__`/`__repr__`.
    if !this.is_float() && string::len(spec) == 0 {
        return crate::repr::to_str(rt, this);
    }
    let number = value_of(rt, this);
    format(rt, number, spec)
}

fn round(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let number = value_of(rt, this);
    let Some(&ndigits) = args.first().filter(|v| !v.is_none()) else {
        return to_int(rt, number.round_ties_even());
    };
    let ndigits = number::index_isize(rt, ndigits, None)?;
    if !number.is_finite() || ndigits > 323 {
        return Ok(Value::from_f64(number));
    }
    if ndigits < -308 {
        return Ok(Value::from_f64(0.0_f64.copysign(number)));
    }
    let (mut numerator, mut denominator) = ratio(number);
    let power = Integer::from(10).pow(ndigits.unsigned_abs() as u32);
    if ndigits >= 0 {
        numerator *= &power;
    } else {
        denominator *= &power;
    }
    let (mut quotient, remainder) = numeric::floor_divmod(&numerator, &denominator);
    let halfway = (&remainder << 1_usize).cmp(&denominator);
    if halfway.is_gt() || (halfway.is_eq() && quotient.bit(0)) {
        quotient += 1;
    }
    let (numerator, denominator) = if ndigits >= 0 {
        (quotient, power)
    } else {
        (quotient * power, Integer::from(1))
    };
    let Ok(result) = int::ratio_to_f64(rt, &numerator, &denominator) else {
        rt.clear_exception();
        return Err(rt.raise(Exc::OverflowError, "rounded value too large to represent"));
    };
    Ok(Value::from_f64(if result == 0.0 {
        result.copysign(number)
    } else {
        result
    }))
}

fn hex(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let number = value_of(rt, this);
    if !number.is_finite() {
        return repr(rt, number);
    }
    let sign = if number.is_sign_negative() { "-" } else { "" };
    if number == 0.0 {
        return string::from_str(rt, &format!("{sign}0x0.0p+0"));
    }
    let bits = number.to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i32;
    let fraction = bits & ((1_u64 << 52) - 1);
    let (leading, exponent) = if exponent == 0 {
        (0, -1022)
    } else {
        (1, exponent - 1023)
    };
    string::from_str(
        rt,
        &format!("{sign}0x{leading}.{fraction:013x}p{exponent:+}"),
    )
}

fn class_result(rt: &mut Rt, cls: Value, number: f64) -> PyResult<Value> {
    let result = Value::from_f64(number);
    if Gc::<Type>::downcast(cls) == Some(rt.ty(BuiltinType::Float)) {
        Ok(result)
    } else {
        call::call(rt, cls, &[result], Value::NONE)
    }
}

fn fromhex(rt: &mut Rt, cls: Value, arg: Value) -> PyResult<Value> {
    let Some(text) = Gc::<Str>::downcast(arg) else {
        // CPython reads the text with `PyUnicode_AsUTF8AndSize`, whose `PyErr_BadArgument`
        // names no type.
        return Err(rt.raise(Exc::TypeError, "bad argument type for built-in operation"));
    };
    let raw = text.to_string();
    let text = raw.trim_matches(|c: char| matches!(c, '\t'..='\r' | ' '));
    let (negative, text) = if let Some(text) = text.strip_prefix('-') {
        (true, text)
    } else {
        (false, text.strip_prefix('+').unwrap_or(text))
    };
    let lower = text.to_ascii_lowercase();
    if matches!(lower.as_str(), "inf" | "infinity" | "nan") {
        let number = if lower == "nan" {
            f64::NAN
        } else {
            f64::INFINITY
        };
        return class_result(rt, cls, if negative { -number } else { number });
    }
    let text = lower.strip_prefix("0x").unwrap_or(&lower);
    let (mantissa, exponent_text) = text
        .split_once('p')
        .map_or((text, None), |(m, e)| (m, Some(e)));
    let mut digits = Vec::new();
    let mut fractional = 0_i64;
    let mut seen_point = false;
    for byte in mantissa.bytes() {
        if byte == b'.' && !seen_point {
            seen_point = true;
            continue;
        }
        if !byte.is_ascii_hexdigit() {
            return hex_error(rt);
        }
        digits.push(byte);
        if seen_point {
            fractional += 1;
        }
    }
    if digits.is_empty() {
        return hex_error(rt);
    }
    let mut exponent = 0_i64;
    if let Some(text) = exponent_text {
        let (negative, text) = if let Some(text) = text.strip_prefix('-') {
            (true, text)
        } else {
            (false, text.strip_prefix('+').unwrap_or(text))
        };
        if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
            return hex_error(rt);
        }
        for b in text.bytes() {
            exponent = exponent
                .saturating_mul(10)
                .saturating_add(i64::from(b - b'0'));
        }
        if negative {
            exponent = -exponent;
        }
    }
    exponent = exponent.saturating_sub(fractional.saturating_mul(4));
    let mut numerator = Integer::parse_bytes(&digits, 16).expect("validated hex digits");
    if numerator.sign() == Sign::NoSign {
        return class_result(rt, cls, if negative { -0.0 } else { 0.0 });
    }
    let top = i128::from(numerator.bits()) + i128::from(exponent);
    if top > 1025 {
        return Err(rt.raise(
            Exc::OverflowError,
            "hexadecimal value too large to represent as a float",
        ));
    }
    if top < -1075 {
        return class_result(rt, cls, if negative { -0.0 } else { 0.0 });
    }
    let denominator = if exponent >= 0 {
        numerator <<= exponent as usize;
        Integer::from(1)
    } else {
        Integer::from(1) << exponent.unsigned_abs() as usize
    };
    if negative {
        numerator = -numerator;
    }
    let Ok(number) = int::ratio_to_f64(rt, &numerator, &denominator) else {
        rt.clear_exception();
        return Err(rt.raise(
            Exc::OverflowError,
            "hexadecimal value too large to represent as a float",
        ));
    };
    class_result(rt, cls, number)
}
fn hex_error<T>(rt: &mut Rt) -> PyResult<T> {
    Err(rt.raise(Exc::ValueError, "invalid hexadecimal floating-point string"))
}
fn from_number(rt: &mut Rt, cls: Value, arg: Value) -> PyResult<Value> {
    let number = number::as_f64(rt, arg)?;
    class_result(rt, cls, number)
}
fn getformat(rt: &mut Rt, _cls: Value, arg: Value) -> PyResult<Value> {
    let Some(text) = Gc::<Str>::downcast(arg) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "__getformat__() argument must be str, not {}",
                rt.arg_type_name(arg)
            ),
        ));
    };
    if !matches!(text.to_string().as_str(), "float" | "double") {
        return Err(rt.raise(
            Exc::ValueError,
            "__getformat__() argument 1 must be 'double' or 'float'",
        ));
    }
    string::from_str(
        rt,
        if cfg!(target_endian = "little") {
            "IEEE, little-endian"
        } else {
            "IEEE, big-endian"
        },
    )
}

fn operand(rt: &mut Rt, arg: Value) -> PyResult<Option<f64>> {
    if let Some(number) = value(rt, arg) {
        return Ok(Some(number));
    }
    if arg.is_int_or_bool() || int::python_object(arg).is_some() {
        return int::to_f64(rt, arg).map(Some);
    }
    Ok(None)
}

macro_rules! binary_methods {
    ($(($forward:ident, $reflected:ident, $op:ident)),* $(,)?) => { $(
        fn $forward(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
            let Some(b) = operand(rt, other)? else { return Ok(Value::NOT_IMPLEMENTED); };
            let a = value_of(rt, this);
            binary(rt, BinOp::$op, a, b)
        }
        fn $reflected(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
            let Some(a) = operand(rt, other)? else { return Ok(Value::NOT_IMPLEMENTED); };
            let b = value_of(rt, this);
            binary(rt, BinOp::$op, a, b)
        }
    )* };
}
binary_methods! { (add, radd, Add), (sub, rsub, Sub), (mul, rmul, Mul), (truediv, rtruediv, TrueDiv), (floordiv, rfloordiv, FloorDiv), (modulo, rmodulo, Mod), (divmod_method, rdivmod, DivMod) }
fn pow(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let Some(other) = operand(rt, args[0])? else {
        return Ok(Value::NOT_IMPLEMENTED);
    };
    if args.len() == 2 && !args[1].is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            "pow() 3rd argument not allowed unless all arguments are integers",
        ));
    }
    let this = value_of(rt, this);
    power(rt, this, other)
}
fn rpow(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let Some(other) = operand(rt, args[0])? else {
        return Ok(Value::NOT_IMPLEMENTED);
    };
    if args.len() == 2 && !args[1].is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            "pow() 3rd argument not allowed unless all arguments are integers",
        ));
    }
    let this = value_of(rt, this);
    power(rt, other, this)
}
macro_rules! comparison_methods {
    ($(($name:ident, $op:ident)),* $(,)?) => { $(
        fn $name(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
            let a = Value::from_f64(value_of(rt, this));
            let b = if let Some(b) = value(rt, other) { Value::from_f64(b) }
                else if other.is_int_or_bool() || int::python_object(other).is_some() { int::to_exact(rt, other)? }
                else { return Ok(Value::NOT_IMPLEMENTED); };
            Ok(Value::from_bool(numeric::compare(a, b, RichOp::$op)))
        }
    )* };
}
comparison_methods! { (eq, Eq), (ne, Ne), (lt, Lt), (le, Le), (gt, Gt), (ge, Ge) }

fn getnewargs(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let value = Value::from_f64(value_of(rt, this));
    tuple::from_slice(rt, &[value])
}

static FLOAT_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(float_new)),
    MethodDef::method("__repr__", NativeFn::NoArgs(repr_method)),
    MethodDef::method("__hash__", NativeFn::NoArgs(hash_method)),
    MethodDef::method("__getnewargs__", NativeFn::NoArgs(getnewargs)),
    MethodDef::method("__bool__", NativeFn::NoArgs(bool_method)),
    MethodDef::method("__int__", NativeFn::NoArgs(int_method)),
    MethodDef::method("__trunc__", NativeFn::NoArgs(int_method)),
    MethodDef::method("__float__", NativeFn::NoArgs(identity)),
    MethodDef::method("__pos__", NativeFn::NoArgs(identity)),
    MethodDef::method("__neg__", NativeFn::NoArgs(neg)),
    MethodDef::method("__abs__", NativeFn::NoArgs(abs)),
    MethodDef::method("__floor__", NativeFn::NoArgs(floor)),
    MethodDef::method("__ceil__", NativeFn::NoArgs(ceil)),
    MethodDef::method(
        "__round__",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: round,
        },
    ),
    MethodDef::method("__format__", NativeFn::OneArg(format_method)),
    MethodDef::method("as_integer_ratio", NativeFn::NoArgs(ratio_method)),
    MethodDef::method("is_integer", NativeFn::NoArgs(is_integer))
        .as_intrinsic(crate::Intrinsic::FloatIsInteger),
    MethodDef::method("conjugate", NativeFn::NoArgs(identity)),
    MethodDef::method("hex", NativeFn::NoArgs(hex)),
    MethodDef::class_method("fromhex", NativeFn::OneArg(fromhex)),
    MethodDef::class_method("from_number", NativeFn::OneArg(from_number)),
    MethodDef::class_method("__getformat__", NativeFn::OneArg(getformat)),
    MethodDef::getter("real", identity),
    MethodDef::getter("imag", imag),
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
    MethodDef::method("__divmod__", NativeFn::OneArg(divmod_method)),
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
];
