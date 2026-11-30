//! `datetime.timedelta` (`delta_*` of `_datetimemodule.c`).

use num_bigint::BigInt;
use objects::{NativeFn, NativeSig, SigArg, SigEffects, SigRet, hashing};

use super::*;

/// `timedelta.__doc__`.
pub(super) const DOC: &str = "Difference between two datetime values.\n\ntimedelta(days=0, \
     seconds=0, microseconds=0, milliseconds=0, minutes=0, hours=0, weeks=0)\n\nAll arguments \
     are optional and default to 0.\nArguments may be integers or floats, and may be positive \
     or negative.";

static NEW_PARAMS: Params<7> = Params {
    name: Some("timedelta"),
    names: [
        "days",
        "seconds",
        "microseconds",
        "milliseconds",
        "minutes",
        "hours",
        "weeks",
    ],
    required: 0,
    positional: 7,
    keywords: true,
};

/// The constructor's components in the order `delta_new` folds them in: the parameter index,
/// its name and microseconds per unit.
const COMPONENTS: [(usize, &str, i64); 7] = [
    (2, "microseconds", 1),
    (3, "milliseconds", 1000),
    (1, "seconds", 1_000_000),
    (4, "minutes", 60_000_000),
    (5, "hours", 3_600_000_000),
    (0, "days", 86_400_000_000),
    (6, "weeks", 604_800_000_000),
];

/// A count of microseconds: machine-sized while it fits, a Python int (or whatever an
/// overridden int operator returned) after.
#[derive(Clone, Copy)]
enum Micros {
    Small(i128),
    Big(Value),
}

impl Micros {
    fn of(value: Value) -> Self {
        match int::exact_small(value) {
            Some(small) => Self::Small(small),
            None => Self::Big(value),
        }
    }

    fn value(self, rt: &mut Rt) -> PyResult<Value> {
        match self {
            Self::Small(small) => int::from_i128(rt, small),
            Self::Big(value) => Ok(value),
        }
    }

    /// `PyNumber_Add(self, other)`.
    fn add(self, rt: &mut Rt, other: Self) -> PyResult<Self> {
        if let (Self::Small(a), Self::Small(b)) = (self, other)
            && let Some(sum) = a.checked_add(b)
        {
            return Ok(Self::Small(sum));
        }
        let (a, b) = (self.value(rt)?, other.value(rt)?);
        Ok(Self::of(number::binary_op(rt, BinOp::Add, a, b)?))
    }

    /// `PyNumber_Multiply(number, factor)` for an `int` `number`.
    fn product(rt: &mut Rt, number: Value, factor: i64) -> PyResult<Self> {
        if let Some(small) = plain_int(number)
            && let Some(product) = small.checked_mul(i128::from(factor))
        {
            return Ok(Self::Small(product));
        }
        let factor = int::from_i64(rt, factor)?;
        Ok(Self::of(number::binary_op(rt, BinOp::Mul, number, factor)?))
    }

    /// Whether the count is odd (`x & 1`).
    fn is_odd(self, rt: &mut Rt) -> PyResult<bool> {
        match self {
            Self::Small(small) => Ok(small & 1 == 1),
            Self::Big(value) => {
                let bit = number::binary_op(rt, BinOp::And, value, small(1))?;
                number::truthy(rt, bit)
            }
        }
    }
}

/// The value of an exact `int` or a `bool` (whose operators are `int`'s), when it fits
/// `i128`: an int subclass may override its operators, so it takes the generic path.
fn plain_int(value: Value) -> Option<i128> {
    if value.is_int_or_bool() {
        Some(i128::from(value.as_int()))
    } else {
        int::exact_small(value)
    }
}

/// `accum`: folds `num` units of `factor` microseconds into `sum`, the float remainder below
/// one microsecond into `leftover`.
fn accumulate(
    rt: &mut Rt,
    tag: &str,
    sum: Micros,
    num: Value,
    factor: i64,
    leftover: &mut f64,
) -> PyResult<Micros> {
    if is_int(num) {
        let product = Micros::product(rt, num, factor)?;
        return sum.add(rt, product);
    }
    if let Some(number) = float_value(rt, num) {
        let whole = number.trunc();
        let product = whole_product(rt, whole, factor)?;
        let sum = sum.add(rt, product)?;
        let fraction = number - whole;
        if fraction == 0.0 {
            return Ok(sum);
        }
        let scaled = factor as f64 * fraction;
        let whole = scaled.trunc();
        *leftover += scaled - whole;
        let part = whole_product(rt, whole, 1)?;
        return sum.add(rt, part);
    }
    let message = format!(
        "unsupported type for timedelta {tag} component: {}",
        rt.type_name(num)
    );
    Err(rt.raise(Exc::TypeError, message))
}

/// `PyLong_FromDouble(whole) * factor` for an integral (or non-finite) `whole`.
fn whole_product(rt: &mut Rt, whole: f64, factor: i64) -> PyResult<Micros> {
    if whole.abs() < 9.0e15 {
        return Ok(Micros::Small(whole as i128 * i128::from(factor)));
    }
    let whole = objects::float::to_int(rt, whole)?;
    Micros::product(rt, whole, factor)
}

/// `timedelta.__new__(cls, days=0, seconds=0, microseconds=0, milliseconds=0, minutes=0,
/// hours=0, weeks=0)`.
fn delta_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let values = parse(rt, &NEW_PARAMS, args, names)?;
    let mut sum = Micros::Small(0);
    let mut leftover = 0.0;
    for (index, tag, factor) in COMPONENTS {
        let num = values[index];
        if !num.is_missing() {
            sum = accumulate(rt, tag, sum, num, factor, &mut leftover)?;
        }
    }
    if leftover != 0.0 {
        // C's `round`: half away from zero, then half to even against the parity of `sum`.
        let mut whole = leftover.round();
        if (whole - leftover).abs() == 0.5 {
            let odd = f64::from(u8::from(sum.is_odd(rt)?));
            whole = 2.0 * ((leftover + odd) * 0.5).round() - odd;
        }
        sum = sum.add(rt, Micros::Small(whole as i128))?;
    }
    let class = Gc::<Type>::downcast(class).expect("__new__ receives a class");
    match sum {
        Micros::Small(us) => delta_from_us(rt, class, us),
        Micros::Big(value) => delta_from_us_value_in(rt, class, value),
    }
}

/// `self` as a timedelta, or `None` when it is not one.
fn as_delta(rt: &Rt, value: Value) -> Option<Delta> {
    is_a(rt, value, &TIMEDELTA_TYPE).then(|| read_delta(rt, value))
}

/// The total microseconds of a `timedelta`, as a Python int.
fn micros_value(rt: &mut Rt, delta: Delta) -> PyResult<Value> {
    int::from_i128(rt, delta.total_us())
}

fn delta_add(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let Some(other) = as_delta(rt, other) else {
        return Ok(Value::NOT_IMPLEMENTED);
    };
    let mine = read_delta(rt, this);
    new_delta(
        rt,
        i64::from(mine.days) + i64::from(other.days),
        i64::from(mine.seconds) + i64::from(other.seconds),
        i64::from(mine.us) + i64::from(other.us),
    )
}

/// `left - right` for two timedeltas.
fn subtract(rt: &mut Rt, left: Delta, right: Delta) -> PyResult<Value> {
    new_delta(
        rt,
        i64::from(left.days) - i64::from(right.days),
        i64::from(left.seconds) - i64::from(right.seconds),
        i64::from(left.us) - i64::from(right.us),
    )
}

fn delta_sub(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let Some(other) = as_delta(rt, other) else {
        return Ok(Value::NOT_IMPLEMENTED);
    };
    let mine = read_delta(rt, this);
    subtract(rt, mine, other)
}

fn delta_rsub(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let Some(other) = as_delta(rt, other) else {
        return Ok(Value::NOT_IMPLEMENTED);
    };
    let mine = read_delta(rt, this);
    subtract(rt, other, mine)
}

/// `delta_negative`: an exact `timedelta`.
pub(super) fn negative(rt: &mut Rt, delta: Delta) -> PyResult<Value> {
    new_delta(
        rt,
        -i64::from(delta.days),
        -i64::from(delta.seconds),
        -i64::from(delta.us),
    )
}

fn delta_neg(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let delta = read_delta(rt, this);
    negative(rt, delta)
}

fn delta_pos(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let delta = read_delta(rt, this);
    new_delta(
        rt,
        i64::from(delta.days),
        i64::from(delta.seconds),
        i64::from(delta.us),
    )
}

fn delta_abs(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if read_delta(rt, this).days < 0 {
        delta_neg(rt, this)
    } else {
        delta_pos(rt, this)
    }
}

fn delta_bool(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(!read_delta(rt, this).is_zero()))
}

/// `multiply_int_timedelta`: `int * delta`.
fn multiply_int(rt: &mut Rt, number: Value, delta: Delta) -> PyResult<Value> {
    if let Some(factor) = plain_int(number)
        && let Some(product) = factor.checked_mul(delta.total_us())
    {
        let class = registered(rt, &TIMEDELTA_TYPE);
        return delta_from_us(rt, class, product);
    }
    let us = micros_value(rt, delta)?;
    let product = number::binary_op(rt, BinOp::Mul, number, us)?;
    delta_from_us_value(rt, product)
}

/// `x == mantissa * 2**exponent` for a finite float.
fn decompose(x: f64) -> (i128, i32) {
    let bits = x.to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i32;
    let fraction = i128::from(bits & ((1 << 52) - 1));
    let (mantissa, exponent) = if exponent == 0 {
        (fraction, -1074)
    } else {
        (fraction | (1 << 52), exponent - 1075)
    };
    if bits >> 63 == 1 {
        (-mantissa, exponent)
    } else {
        (mantissa, exponent)
    }
}

/// `us * x` rounded half to even, for a finite `x`; `None` past `i128` (the C int overflow).
fn scale_exact(us: i128, x: f64) -> Option<i128> {
    let (mantissa, exponent) = decompose(x);
    let product = us * mantissa;
    if product == 0 {
        return Some(0);
    }
    if exponent >= 0 {
        if exponent > 125 || product.unsigned_abs() >> (125 - exponent) != 0 {
            return None;
        }
        return Some(product << exponent);
    }
    if exponent <= -127 {
        return Some(0);
    }
    divide_nearest_i128(product, 1 << -exponent)
}

/// `us / x` rounded half to even, for a finite nonzero `x`; `None` past `i128`.
fn divide_exact(us: i128, x: f64) -> Option<i128> {
    let (mantissa, exponent) = decompose(x);
    if us == 0 {
        return Some(0);
    }
    if exponent <= 0 {
        let shift = -exponent;
        if shift > 125 || us.unsigned_abs() >> (125 - shift) != 0 {
            return None;
        }
        return divide_nearest_i128(us << shift, mantissa);
    }
    if exponent >= 70 {
        return Some(0);
    }
    divide_nearest_i128(us, mantissa << exponent)
}

/// `multiply_truedivide_timedelta_float`: `delta * x` (`divide` false) or `delta / x`,
/// through `x.as_integer_ratio()`.
fn scale_by_float(rt: &mut Rt, delta: Delta, x: Value, divide: bool) -> PyResult<Value> {
    if x.is_float() {
        let number = x.as_f64();
        if number.is_finite() && !(divide && number == 0.0) {
            let scaled = if divide {
                divide_exact(delta.total_us(), number)
            } else {
                scale_exact(delta.total_us(), number)
            };
            let class = registered(rt, &TIMEDELTA_TYPE);
            return match scaled {
                Some(us) => delta_from_us(rt, class, us),
                None => Err(rt.raise(Exc::OverflowError, C_INT_OVERFLOW)),
            };
        }
    }
    let us = micros_value(rt, delta)?;
    let ratio = call_method(rt, x, "as_integer_ratio", &[])?;
    let Some(pair) = Gc::<tuple::Tuple>::downcast(ratio) else {
        let message = format!(
            "unexpected return type from as_integer_ratio(): expected tuple, not '{}'",
            rt.type_name(ratio)
        );
        return Err(rt.raise(Exc::TypeError, message));
    };
    if tuple::len(pair) != 2 {
        return Err(rt.raise(Exc::ValueError, "as_integer_ratio() must return a 2-tuple"));
    }
    let (numerator, denominator) = (tuple::item(pair, 0), tuple::item(pair, 1));
    let (multiplier, divisor) = if divide {
        (denominator, numerator)
    } else {
        (numerator, denominator)
    };
    let product = number::binary_op(rt, BinOp::Mul, us, multiplier)?;
    let result = divide_nearest(rt, product, divisor)?;
    delta_from_us_value(rt, result)
}

fn delta_mul(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let delta = read_delta(rt, this);
    if is_int(other) {
        multiply_int(rt, other, delta)
    } else if float_value(rt, other).is_some() {
        scale_by_float(rt, delta, other, false)
    } else {
        Ok(Value::NOT_IMPLEMENTED)
    }
}

fn delta_floordiv(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let delta = read_delta(rt, this);
    if is_int(other) {
        if let Some(divisor) = plain_int(other)
            && divisor != 0
        {
            let class = registered(rt, &TIMEDELTA_TYPE);
            return delta_from_us(rt, class, floor_divide(delta.total_us(), divisor));
        }
        let us = micros_value(rt, delta)?;
        let quotient = number::binary_op(rt, BinOp::FloorDiv, us, other)?;
        return delta_from_us_value(rt, quotient);
    }
    if let Some(other) = as_delta(rt, other) {
        return floor_divide_deltas(rt, delta, other);
    }
    Ok(Value::NOT_IMPLEMENTED)
}

/// Python's `a // b` for a nonzero `b` whose quotient fits (`|a| < 2**68`).
const fn floor_divide(a: i128, b: i128) -> i128 {
    let quotient = a / b;
    if a % b != 0 && ((a < 0) != (b < 0)) {
        quotient - 1
    } else {
        quotient
    }
}

/// `divide_timedelta_timedelta`: `left // right`, an int.
fn floor_divide_deltas(rt: &mut Rt, left: Delta, right: Delta) -> PyResult<Value> {
    let (a, b) = (left.total_us(), right.total_us());
    if b != 0 {
        return int::from_i128(rt, floor_divide(a, b));
    }
    let (a, b) = (micros_value(rt, left)?, micros_value(rt, right)?);
    number::binary_op(rt, BinOp::FloorDiv, a, b)
}

fn delta_rfloordiv(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    match as_delta(rt, other) {
        Some(other) => {
            let mine = read_delta(rt, this);
            floor_divide_deltas(rt, other, mine)
        }
        None => Ok(Value::NOT_IMPLEMENTED),
    }
}

/// `truedivide_timedelta_timedelta`: `left / right`, a float.
fn true_divide_deltas(rt: &mut Rt, left: Delta, right: Delta) -> PyResult<Value> {
    const EXACT: i128 = 1 << 53;
    let (a, b) = (left.total_us(), right.total_us());
    if b != 0 && a.abs() <= EXACT && b.abs() <= EXACT {
        return Ok(Value::from_f64(a as f64 / b as f64));
    }
    let (a, b) = (micros_value(rt, left)?, micros_value(rt, right)?);
    number::binary_op(rt, BinOp::TrueDiv, a, b)
}

fn delta_truediv(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let delta = read_delta(rt, this);
    if let Some(other) = as_delta(rt, other) {
        return true_divide_deltas(rt, delta, other);
    }
    if float_value(rt, other).is_some() {
        return scale_by_float(rt, delta, other, true);
    }
    if is_int(other) {
        let us = micros_value(rt, delta)?;
        let quotient = divide_nearest(rt, us, other)?;
        return delta_from_us_value(rt, quotient);
    }
    Ok(Value::NOT_IMPLEMENTED)
}

fn delta_rtruediv(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    match as_delta(rt, other) {
        Some(other) => {
            let mine = read_delta(rt, this);
            true_divide_deltas(rt, other, mine)
        }
        None => Ok(Value::NOT_IMPLEMENTED),
    }
}

/// `delta_remainder`: `left % right`.
fn remainder(rt: &mut Rt, left: Delta, right: Delta) -> PyResult<Value> {
    let (a, b) = (left.total_us(), right.total_us());
    if b != 0 {
        let mut rest = a % b;
        if rest != 0 && ((rest < 0) != (b < 0)) {
            rest += b;
        }
        let class = registered(rt, &TIMEDELTA_TYPE);
        return delta_from_us(rt, class, rest);
    }
    let (a, b) = (micros_value(rt, left)?, micros_value(rt, right)?);
    let rest = number::binary_op(rt, BinOp::Mod, a, b)?;
    delta_from_us_value(rt, rest)
}

fn delta_mod(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    match as_delta(rt, other) {
        Some(other) => {
            let mine = read_delta(rt, this);
            remainder(rt, mine, other)
        }
        None => Ok(Value::NOT_IMPLEMENTED),
    }
}

fn delta_rmod(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    match as_delta(rt, other) {
        Some(other) => {
            let mine = read_delta(rt, this);
            remainder(rt, other, mine)
        }
        None => Ok(Value::NOT_IMPLEMENTED),
    }
}

/// `delta_divmod`: `(left // right, left % right)`.
fn divide_with_remainder(rt: &mut Rt, left: Delta, right: Delta) -> PyResult<Value> {
    let quotient = floor_divide_deltas(rt, left, right)?;
    let rest = remainder(rt, left, right)?;
    tuple::from_slice(rt, &[quotient, rest])
}

fn delta_divmod(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    match as_delta(rt, other) {
        Some(other) => {
            let mine = read_delta(rt, this);
            divide_with_remainder(rt, mine, other)
        }
        None => Ok(Value::NOT_IMPLEMENTED),
    }
}

fn delta_rdivmod(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    match as_delta(rt, other) {
        Some(other) => {
            let mine = read_delta(rt, this);
            divide_with_remainder(rt, other, mine)
        }
        None => Ok(Value::NOT_IMPLEMENTED),
    }
}

/// `delta_richcompare`.
fn compare(rt: &mut Rt, this: Value, other: Value, op: RichOp) -> PyResult<Value> {
    match as_delta(rt, other) {
        Some(other) => Ok(compare_result(read_delta(rt, this).cmp(&other), op)),
        None => Ok(Value::NOT_IMPLEMENTED),
    }
}

fn delta_eq(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, RichOp::Eq)
}
fn delta_ne(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, RichOp::Ne)
}
fn delta_lt(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, RichOp::Lt)
}
fn delta_le(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, RichOp::Le)
}
fn delta_gt(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, RichOp::Gt)
}
fn delta_ge(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, RichOp::Ge)
}

/// `delta_hash`: the hash of `(days, seconds, microseconds)`, cached.
pub(super) fn hash(rt: &mut Rt, this: Value) -> PyResult<i64> {
    let cached = field(rt, this, layout::DELTA_HASH);
    if !cached.is_unbound() {
        return Ok(int::to_i64(cached).unwrap_or(-1));
    }
    let delta = read_delta(rt, this);
    let state = state(rt, delta)?;
    let hash = hashing::hash(rt, state)?;
    let value = int::from_i64(rt, hash)?;
    set_field(rt, this, layout::DELTA_HASH, value);
    Ok(hash)
}

fn delta_hash(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let hash = hash(rt, this)?;
    int::from_i64(rt, hash)
}

/// `delta_getstate`: `(days, seconds, microseconds)`.
fn state(rt: &mut Rt, delta: Delta) -> PyResult<Value> {
    let fields = [delta.days, delta.seconds, delta.us].map(|part| small(i64::from(part)));
    tuple::from_slice(rt, &fields)
}

/// `delta_repr`: `datetime.timedelta(days=1, seconds=2, microseconds=3)`.
pub(super) fn repr_text(name: &str, delta: Delta) -> String {
    let mut parts = Vec::with_capacity(3);
    if delta.days != 0 {
        parts.push(format!("days={}", delta.days));
    }
    if delta.seconds != 0 {
        parts.push(format!("seconds={}", delta.seconds));
    }
    if delta.us != 0 {
        parts.push(format!("microseconds={}", delta.us));
    }
    if parts.is_empty() {
        parts.push("0".to_owned());
    }
    format!("{name}({})", parts.join(", "))
}

fn delta_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let delta = read_delta(rt, this);
    let text = repr_text(&rt.type_name(this).to_string(), delta);
    string::from_str(rt, &text)
}

fn delta_str(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let Delta { days, seconds, us } = read_delta(rt, this);
    let (minutes, second) = (seconds / 60, seconds % 60);
    let (hours, minute) = (minutes / 60, minutes % 60);
    let mut text = String::with_capacity(32);
    if days != 0 {
        let plural = if days == 1 || days == -1 { "" } else { "s" };
        text.push_str(&format!("{days} day{plural}, "));
    }
    text.push_str(&format!("{hours}:{minute:02}:{second:02}"));
    if us != 0 {
        text.push_str(&format!(".{us:06}"));
    }
    string::from_str(rt, &text)
}

/// `timedelta.total_seconds()`: total microseconds / 10**6, correctly rounded.
fn total_seconds(rt: &mut Rt, this: Value) -> f64 {
    let us = read_delta(rt, this).total_us();
    if us.unsigned_abs() <= 1 << 53 {
        return us as f64 / 1e6;
    }
    // Two exact integers: the quotient is the correctly rounded `int / int`.
    int::ratio_to_f64(rt, &BigInt::from(us), &BigInt::from(1_000_000)).unwrap_or(0.0)
}

fn delta_total_seconds(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_f64(total_seconds(rt, this)))
}

extern "C" fn total_seconds_typed(th: *mut abi::Thread, this: Value) -> f64 {
    // SAFETY: compiled code passes the running thread, with its state published.
    let rt = unsafe { Rt::from_thread(th) };
    total_seconds(rt, this)
}

/// `timedelta.total_seconds`: reads the immutable fields of its receiver only.
static TOTAL_SECONDS_SIG: NativeSig = NativeSig {
    entry: total_seconds_typed as *const (),
    thread: true,
    args: &[SigArg::Value],
    ret: SigRet::F64,
    effects: SigEffects::PURE,
};

fn delta_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let delta = read_delta(rt, this);
    let state = state(rt, delta)?;
    let class = rt.type_of(this).value(rt);
    tuple::from_slice(rt, &[class, state])
}

fn days(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, layout::DELTA_DAYS))
}
fn seconds(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, layout::DELTA_SECONDS))
}
fn microseconds(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, layout::DELTA_MICROSECONDS))
}

/// `timedelta` arithmetic reads only timedeltas and allocates the result.
const ARITHMETIC: SigEffects = SigEffects::ALLOCATES.union(SigEffects::THROWS);
typed_binary!(ADD_SIG, add_typed, delta_add, ARITHMETIC);
typed_binary!(SUB_SIG, sub_typed, delta_sub, ARITHMETIC);
typed_binary!(EQ_SIG, eq_typed, delta_eq, SigEffects::PURE);
typed_binary!(LT_SIG, lt_typed, delta_lt, SigEffects::PURE);

/// The namespace of `timedelta`.
pub(super) static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(delta_new)),
    MethodDef::method("__repr__", NativeFn::NoArgs(delta_repr)),
    MethodDef::method("__str__", NativeFn::NoArgs(delta_str)),
    MethodDef::method("__hash__", NativeFn::NoArgs(delta_hash)),
    MethodDef::method("__eq__", NativeFn::OneArg(delta_eq)).with_sig(&EQ_SIG),
    MethodDef::method("__ne__", NativeFn::OneArg(delta_ne)),
    MethodDef::method("__lt__", NativeFn::OneArg(delta_lt)).with_sig(&LT_SIG),
    MethodDef::method("__le__", NativeFn::OneArg(delta_le)),
    MethodDef::method("__gt__", NativeFn::OneArg(delta_gt)),
    MethodDef::method("__ge__", NativeFn::OneArg(delta_ge)),
    MethodDef::method("__add__", NativeFn::OneArg(delta_add)).with_sig(&ADD_SIG),
    MethodDef::method("__radd__", NativeFn::OneArg(delta_add)),
    MethodDef::method("__sub__", NativeFn::OneArg(delta_sub)).with_sig(&SUB_SIG),
    MethodDef::method("__rsub__", NativeFn::OneArg(delta_rsub)),
    MethodDef::method("__mul__", NativeFn::OneArg(delta_mul)),
    MethodDef::method("__rmul__", NativeFn::OneArg(delta_mul)),
    MethodDef::method("__mod__", NativeFn::OneArg(delta_mod)),
    MethodDef::method("__rmod__", NativeFn::OneArg(delta_rmod)),
    MethodDef::method("__divmod__", NativeFn::OneArg(delta_divmod)),
    MethodDef::method("__rdivmod__", NativeFn::OneArg(delta_rdivmod)),
    MethodDef::method("__neg__", NativeFn::NoArgs(delta_neg)),
    MethodDef::method("__pos__", NativeFn::NoArgs(delta_pos)),
    MethodDef::method("__abs__", NativeFn::NoArgs(delta_abs)),
    MethodDef::method("__bool__", NativeFn::NoArgs(delta_bool)),
    MethodDef::method("__floordiv__", NativeFn::OneArg(delta_floordiv)),
    MethodDef::method("__rfloordiv__", NativeFn::OneArg(delta_rfloordiv)),
    MethodDef::method("__truediv__", NativeFn::OneArg(delta_truediv)),
    MethodDef::method("__rtruediv__", NativeFn::OneArg(delta_rtruediv)),
    MethodDef::method("total_seconds", NativeFn::NoArgs(delta_total_seconds))
        .with_sig(&TOTAL_SECONDS_SIG)
        .with_doc("total_seconds($self, /)\n--\n\nTotal seconds in the duration."),
    MethodDef::method("__reduce__", NativeFn::NoArgs(delta_reduce))
        .with_doc("__reduce__($self, /)\n--\n\n__reduce__() -> (cls, state)"),
    MethodDef::getter("days", days)
        .as_member()
        .with_doc("Number of days."),
    MethodDef::getter("seconds", seconds)
        .as_member()
        .with_doc("Number of seconds (>= 0 and less than 1 day)."),
    MethodDef::getter("microseconds", microseconds)
        .as_member()
        .with_doc("Number of microseconds (>= 0 and less than 1 second)."),
];

#[cfg(test)]
mod tests {
    use super::{divide_exact, scale_exact};

    /// Float scaling rounds the exact rational product half to even, as CPython's
    /// `as_integer_ratio` arithmetic does.
    #[test]
    fn float_scaling_is_exact() {
        assert_eq!(scale_exact(3, 0.5), Some(2));
        assert_eq!(scale_exact(5, 0.5), Some(2));
        assert_eq!(scale_exact(-5, 0.5), Some(-2));
        assert_eq!(scale_exact(1_000_000, 0.1), Some(100_000));
        assert_eq!(scale_exact(1, 1e300), None);
        assert_eq!(scale_exact(0, 1e300), Some(0));
        assert_eq!(scale_exact(1, 1e-300), Some(0));
        assert_eq!(divide_exact(3, 2.0), Some(2));
        assert_eq!(divide_exact(1_000_000, 3.0), Some(333_333));
        assert_eq!(divide_exact(1, 1e-300), None);
        assert_eq!(divide_exact(1, 1e300), Some(0));
    }
}
