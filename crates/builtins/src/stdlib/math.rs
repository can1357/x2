//! CPython-compatible real mathematics, compensated sums and arbitrary-precision combinatorics.

use core::hint::cold_path;

use abi::Value;
use objects::{
    BinOp, Exc, Gc, Intrinsic, LeafArg, MethodDef, Name, NativeFn, PyResult, Rt, SigEffects, Slot,
    TypeFlags, call, container, float, int, number, string, tuple,
};
use vm::VmThread;
use vm::native::predicates;

// These are the same platform C entry points used by CPython. Keeping the FFI
// together also prevents Rust's intrinsic implementations from changing rounding.
pub(crate) mod libm {
    unsafe extern "C" {
        /// The platform C math-library entry point of the same name.
        pub(crate) fn acos(x: f64) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn acosh(x: f64) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn asin(x: f64) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn asinh(x: f64) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn atan(x: f64) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn atan2(x: f64, y: f64) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn atanh(x: f64) -> f64;
        /// The platform C math-library entry point of the same name.
        #[cfg(not(target_os = "linux"))]
        pub(crate) fn cbrt(x: f64) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn cos(x: f64) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn cosh(x: f64) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn erf(x: f64) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn erfc(x: f64) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn exp(x: f64) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn exp2(x: f64) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn expm1(x: f64) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn log(x: f64) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn log2(x: f64) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn log10(x: f64) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn log1p(x: f64) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn sin(x: f64) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn sinh(x: f64) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn sqrt(x: f64) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn tan(x: f64) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn tanh(x: f64) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn pow(x: f64, y: f64) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn fmod(x: f64, y: f64) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn frexp(x: f64, e: *mut libc::c_int) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn ldexp(x: f64, e: libc::c_int) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn modf(x: f64, integer: *mut f64) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn nextafter(x: f64, y: f64) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn fma(x: f64, y: f64, z: f64) -> f64;
        /// The platform C math-library entry point of the same name.
        pub(crate) fn hypot(x: f64, y: f64) -> f64;
    }

    /// glibc's `cbrt`, which CPython calls. A plain declaration would bind to the executable's
    /// own `cbrt`: compiler-builtins' port of musl's, a local definition the linker takes
    /// before libm's, whose last bit differs from glibc's on some inputs.
    ///
    /// # Safety
    /// None beyond the C function's: it accepts every binary64.
    #[cfg(target_os = "linux")]
    pub unsafe extern "C" fn cbrt(x: f64) -> f64 {
        static GLIBC: std::sync::LazyLock<unsafe extern "C" fn(f64) -> f64> =
            std::sync::LazyLock::new(|| {
                // SAFETY: a lookup of a NUL-terminated name in the global scope, where the
                // executable's local `cbrt` is not visible.
                let address = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"cbrt".as_ptr()) };
                assert!(!address.is_null(), "libm exports cbrt");
                // SAFETY: libm's `cbrt` is `double cbrt(double)`.
                unsafe {
                    core::mem::transmute::<*mut libc::c_void, unsafe extern "C" fn(f64) -> f64>(
                        address,
                    )
                }
            });
        // SAFETY: the caller's contract.
        unsafe { (*GLIBC)(x) }
    }
}

const fn boolean(value: bool) -> Value {
    if value { Value::TRUE } else { Value::FALSE }
}

fn domain(rt: &mut Rt) -> objects::Raised {
    rt.raise(Exc::ValueError, "math domain error")
}

fn range(rt: &mut Rt) -> objects::Raised {
    rt.raise(Exc::OverflowError, "math range error")
}

fn input_error(rt: &mut Rt, description: &str, x: f64) -> objects::Raised {
    rt.raise(
        Exc::ValueError,
        format!("{description}, got {}", float::repr_text(x)),
    )
}

fn unary(
    rt: &mut Rt,
    value: Value,
    f: unsafe extern "C" fn(f64) -> f64,
    description: Option<&str>,
    overflow: Overflow,
) -> PyResult<Value> {
    let x = number::as_f64(rt, value)?;
    // SAFETY: libm functions accept every binary64 input.
    let y = unsafe { f(x) };
    if (y.is_nan() && !x.is_nan())
        || (y.is_infinite() && x.is_finite() && matches!(overflow, Overflow::Domain))
    {
        cold_path();
        return Err(match description {
            Some(text) => input_error(rt, text, x),
            None => domain(rt),
        });
    }
    if y.is_infinite() && x.is_finite() {
        cold_path();
        return Err(range(rt));
    }
    Ok(Value::from_f64(y))
}

enum Overflow {
    Domain,
    Range,
}

macro_rules! unary_functions {
    ($( $name:ident, $overflow:ident, $description:expr; )*) => {$ (
        fn $name(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
            unary(rt, value, libm::$name, $description, Overflow::$overflow)
        }
    )*};
}
unary_functions! {
    acos, Domain, Some("expected a number in range from -1 up to 1");
    acosh, Domain, Some("expected argument value not less than 1");
    asin, Domain, Some("expected a number in range from -1 up to 1");
    asinh, Domain, None;
    atan, Domain, None;
    atanh, Domain, Some("expected a number between -1 and 1");
    cbrt, Domain, None;
    cos, Domain, Some("expected a finite input");
    cosh, Range, None;
    erf, Range, None;
    erfc, Range, None;
    exp, Range, None;
    exp2, Range, None;
    expm1, Range, None;
    sin, Domain, Some("expected a finite input");
    sinh, Range, None;
    sqrt, Domain, Some("expected a nonnegative input");
    tan, Domain, Some("expected a finite input");
    tanh, Domain, None;
}

fn fabs(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    Ok(Value::from_f64(number::as_f64(rt, value)?.abs()))
}

fn log1p(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let x = number::as_f64(rt, value)?;
    if x <= -1.0 {
        return Err(input_error(rt, "expected argument value > -1", x));
    }
    // CPython's m_log1p preserves signed zero and compensates rounded 1+x.
    let y = if x.abs() < 2.220446049250313e-16 {
        x
    } else {
        // SAFETY: every binary64 is accepted by libm.
        unsafe { libm::log1p(x) }
    };
    Ok(Value::from_f64(y))
}

fn isinf(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    Ok(boolean(number::as_f64(rt, value)?.is_infinite()))
}
fn isnormal(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    Ok(boolean(number::as_f64(rt, value)?.is_normal()))
}
fn issubnormal(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    Ok(boolean(number::as_f64(rt, value)?.is_subnormal()))
}
fn signbit(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    Ok(boolean(number::as_f64(rt, value)?.is_sign_negative()))
}
fn degrees(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    Ok(Value::from_f64(
        number::as_f64(rt, value)? * (180.0 / core::f64::consts::PI),
    ))
}
fn radians(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    Ok(Value::from_f64(
        number::as_f64(rt, value)? * (core::f64::consts::PI / 180.0),
    ))
}

fn rounding(rt: &mut Rt, value: Value, method: Name) -> PyResult<Value> {
    if !value.is_float() {
        if let Some(method) = objects::mro::lookup_name_cached(rt, rt.type_of(value), method) {
            return call::call_method_value(rt, method, value, &[], Value::NONE);
        }
        if method == Name::Trunc {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "type {} doesn't define __trunc__ method",
                    rt.type_name(value)
                ),
            ));
        }
    }
    let x = number::as_f64(rt, value)?;
    float::to_int(
        rt,
        match method {
            Name::Floor => x.floor(),
            Name::Ceil => x.ceil(),
            _ => x.trunc(),
        },
    )
}
fn ceil(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    rounding(rt, value, Name::Ceil)
}
fn floor(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    rounding(rt, value, Name::Floor)
}
fn trunc(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    rounding(rt, value, Name::Trunc)
}

/// Checks the arity of a positional-only `math` or `math.integer` function; `module` is the
/// `__name__` prefix of the no-keywords message.
pub(super) fn positional(
    rt: &mut Rt,
    module: &str,
    name: &str,
    args: &[Value],
    names: Value,
    min: usize,
    max: usize,
) -> PyResult<()> {
    if !names.is_none() && tuple::len(Gc::<tuple::Tuple>::downcast(names).expect("keywords")) != 0 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{module}.{name}() takes no keyword arguments"),
        ));
    }
    if args.len() < min || args.len() > max {
        let count = args.len();
        let message = if min == max {
            format!("{name} expected {min} arguments, got {count}")
        } else if count < min {
            format!("{name} expected at least {min} argument, got {count}")
        } else {
            format!("{name} expected at most {max} arguments, got {count}")
        };
        return Err(rt.raise(Exc::TypeError, message));
    }
    Ok(())
}

fn clinic<const N: usize>(
    rt: &mut Rt,
    name: &str,
    args: &[Value],
    names: Value,
    positional: usize,
    keywords: [&str; N],
) -> PyResult<[Value; N]> {
    let names = Gc::<tuple::Tuple>::downcast(names);
    let nk = names.map_or(0, tuple::len);
    let np = args.len() - nk;
    if args.len() > positional + N {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{name}() takes at most {} arguments ({} given)",
                positional + N,
                args.len()
            ),
        ));
    }
    if np != positional {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{name}() takes exactly {positional} positional argument{} ({np} given)",
                if positional == 1 { "" } else { "s" }
            ),
        ));
    }
    let mut result = [Value::MISSING; N];
    for i in 0..nk {
        let key = tuple::item(names.expect("keyword tuple"), i);
        let text = Gc::<string::Str>::downcast(key).expect("keyword string");
        let Some(index) = keywords
            .iter()
            .position(|name| crate::module::name_is(key, name))
        else {
            return Err(rt.raise(
                Exc::TypeError,
                format!("{name}() got an unexpected keyword argument '{}'", *text),
            ));
        };
        result[index] = args[np + i];
    }
    Ok(result)
}

fn pair(rt: &mut Rt, args: &[Value]) -> PyResult<(f64, f64)> {
    let x = number::as_f64(rt, args[0])?;
    let y = number::as_f64(rt, args[1])?;
    Ok((x, y))
}

macro_rules! positional_functions {
    ($( $name:ident, $body:ident, $min:expr, $max:expr; )*) => {$ (
        fn $name(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
            positional(rt, "math", stringify!($name), args, names, $min, $max)?;
            $body(rt, args)
        }
    )*};
}
positional_functions! {
    atan2, atan2_impl, 2, 2;
    copysign, copysign_impl, 2, 2;
    fmod, fmod_impl, 2, 2;
    remainder, remainder_impl, 2, 2;
    pow, pow_impl, 2, 2;
    fma, fma_impl, 3, 3;
    log, log_impl, 1, 2;
    ldexp, ldexp_impl, 2, 2;
    dist, dist_impl, 2, 2;
    sumprod, sumprod_impl, 2, 2;
    hypot, hypot_impl, 0, usize::MAX;
    fmax, fmax_impl, 2, 2;
    fmin, fmin_impl, 2, 2;
}

fn atan2_impl(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let (x, y) = pair(rt, args)?;
    // SAFETY: atan2 accepts every binary64 pair.
    Ok(Value::from_f64(unsafe { libm::atan2(x, y) }))
}
/// Which of two equal operands (`-0.0` and `+0.0`) C99 `fmax`/`fmin` return in the oracle:
/// clang inlines both, and arm64's `fmaxnm`/`fminnm` order `+0.0` above `-0.0` (macOS, both
/// architectures' expectations), while x86-64's `maxsd`/`minsd` lowering returns the first
/// operand (Linux).
const FIRST_OF_EQUAL_ZEROS: bool = cfg!(target_os = "linux");

// C99 fmax/fmin: a NaN argument yields the other one; equal zeros as [`FIRST_OF_EQUAL_ZEROS`].
fn fmax_impl(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let (x, y) = pair(rt, args)?;
    let r = if x.is_nan() {
        y
    } else if y.is_nan() {
        x
    } else if x == y {
        if FIRST_OF_EQUAL_ZEROS || !x.is_sign_negative() {
            x
        } else {
            y
        }
    } else if x > y {
        x
    } else {
        y
    };
    Ok(Value::from_f64(r))
}
fn fmin_impl(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let (x, y) = pair(rt, args)?;
    let r = if x.is_nan() {
        y
    } else if y.is_nan() {
        x
    } else if x == y {
        if FIRST_OF_EQUAL_ZEROS || x.is_sign_negative() {
            x
        } else {
            y
        }
    } else if x < y {
        x
    } else {
        y
    };
    Ok(Value::from_f64(r))
}
fn copysign_impl(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let (x, y) = pair(rt, args)?;
    Ok(Value::from_f64(x.copysign(y)))
}
fn fmod_impl(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let (x, y) = pair(rt, args)?;
    if !x.is_nan() && !y.is_nan() && (x.is_infinite() || y == 0.0) {
        return Err(domain(rt));
    }
    // SAFETY: fmod accepts every binary64 pair.
    Ok(Value::from_f64(unsafe { libm::fmod(x, y) }))
}
fn remainder_impl(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let (x, y) = pair(rt, args)?;
    let r = if x.is_finite() && y.is_finite() {
        if y == 0.0 {
            return Err(domain(rt));
        }
        let a = x.abs();
        let b = y.abs();
        // SAFETY: b is finite and nonzero.
        let m = unsafe { libm::fmod(a, b) };
        let c = b - m;
        let r = if m < c {
            m
        } else if m > c {
            -c
        } else {
            // SAFETY: b is finite and nonzero.
            m - 2.0 * unsafe { libm::fmod(0.5 * (a - m), b) }
        };
        1.0_f64.copysign(x) * r
    } else if x.is_nan() {
        x
    } else if y.is_nan() {
        y
    } else if x.is_infinite() {
        return Err(domain(rt));
    } else {
        x
    };
    Ok(Value::from_f64(r))
}
fn pow_impl(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let (x, y) = pair(rt, args)?;
    let r = if !x.is_finite() || !y.is_finite() {
        if x.is_nan() {
            if y == 0.0 { 1.0 } else { x }
        } else if y.is_nan() {
            if x == 1.0 { 1.0 } else { y }
        } else if x.is_infinite() {
            // SAFETY: y is non-NaN; fmod accepts infinities as well.
            let odd = y.is_finite() && unsafe { libm::fmod(y.abs(), 2.0) } == 1.0;
            if y > 0.0 {
                if odd { x } else { x.abs() }
            } else if y == 0.0 {
                1.0
            } else if odd {
                0.0_f64.copysign(x)
            } else {
                0.0
            }
        } else if x.abs() == 1.0 {
            1.0
        } else if (y > 0.0 && x.abs() > 1.0) || (y < 0.0 && x.abs() < 1.0) {
            f64::INFINITY
        } else {
            0.0
        }
    } else {
        let r = if x > 0.0 {
            // `x ** y` exactly, half-integer powers included (ADR 0160).
            float::positive_power(x, y)
        } else {
            // SAFETY: pow accepts every finite binary64 pair.
            unsafe { libm::pow(x, y) }
        };
        if r.is_nan() || (x == 0.0 && r.is_infinite()) {
            return Err(domain(rt));
        }
        if r.is_infinite() {
            return Err(range(rt));
        }
        r
    };
    Ok(Value::from_f64(r))
}
fn fma_impl(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let (x, y) = pair(rt, args)?;
    let z = number::as_f64(rt, args[2])?;
    // SAFETY: fma accepts every binary64 triple.
    let r = unsafe { libm::fma(x, y, z) };
    if r.is_nan() && !x.is_nan() && !y.is_nan() && !z.is_nan() {
        return Err(rt.raise(Exc::ValueError, "invalid operation in fma"));
    }
    if r.is_infinite() && x.is_finite() && y.is_finite() && z.is_finite() {
        return Err(rt.raise(Exc::OverflowError, "overflow in fma"));
    }
    Ok(Value::from_f64(r))
}

fn log_value(rt: &mut Rt, value: Value, f: unsafe extern "C" fn(f64) -> f64) -> PyResult<f64> {
    if rt.has_type_flags(value, TypeFlags::INT_SUBCLASS) {
        return log_int(rt, value, f);
    }
    let x = match number::as_f64(rt, value) {
        Ok(x) => x,
        // CPython 3.15: an `__index__` object too large for a float is logged as an int.
        Err(_)
            if rt.pending_matches(Exc::OverflowError)
                && rt.type_of(value).slot(Slot::Index).is_some() =>
        {
            rt.clear_exception();
            let value = number::index(rt, value)?;
            return log_int(rt, value, f);
        }
        Err(error) => return Err(error),
    };
    if x <= 0.0 {
        return Err(input_error(rt, "expected a positive input", x));
    }
    // SAFETY: input is positive or NaN.
    Ok(unsafe { f(x) })
}

/// `loghelper_int`: logs of ints too large for a float use their binary exponent.
fn log_int(rt: &mut Rt, value: Value, f: unsafe extern "C" fn(f64) -> f64) -> PyResult<f64> {
    if int::is_negative(value) || int::to_i64(value) == Some(0) {
        return Err(rt.raise(Exc::ValueError, "expected a positive input"));
    }
    match int::to_f64(rt, value) {
        // SAFETY: input is a positive finite double.
        Ok(x) => return Ok(unsafe { f(x) }),
        Err(_) if rt.catch(Exc::OverflowError) => {}
        Err(error) => return Err(error),
    }
    let (mantissa, exponent) = int::with_big(value, |n| {
        let bits = n.bits();
        let shift = bits - 53;
        let mut top = int::integer_i64(&(n >> shift)).expect("53 bits") as u64;
        if n.bit(shift - 1)
            && (n.trailing_zeros().is_some_and(|zeros| zeros < shift - 1) || top & 1 != 0)
        {
            top += 1;
        }
        if top == 1 << 53 {
            (0.5, bits + 1)
        } else {
            (top as f64 / 9007199254740992.0, bits)
        }
    });
    // SAFETY: mantissa and 2 are positive finite values. The pinned macOS
    // CPython's Clang build contracts this multiply-add into one operation.
    Ok(unsafe { libm::fma(f(2.0), exponent as f64, f(mantissa)) })
}
fn log_impl(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let x = log_value(rt, args[0], libm::log)?;
    let r = if args.len() == 2 {
        let base = log_value(rt, args[1], libm::log)?;
        if base == 0.0 {
            return Err(rt.raise(Exc::ZeroDivisionError, "division by zero"));
        }
        x / base
    } else {
        x
    };
    Ok(Value::from_f64(r))
}
fn log2(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    log_value(rt, value, libm::log2).map(Value::from_f64)
}
fn log10(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    log_value(rt, value, libm::log10).map(Value::from_f64)
}

fn frexp(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let x = number::as_f64(rt, value)?;
    let mut e = 0;
    // SAFETY: e points to a live C int; frexp accepts every finite double.
    let m = if x.is_finite() && x != 0.0 {
        // SAFETY: e points to a live C int; frexp accepts every finite double.
        unsafe { libm::frexp(x, &raw mut e) }
    } else {
        x
    };
    tuple::from_slice(
        rt,
        &[Value::from_f64(m), Value::int(i64::from(e)).expect("C int")],
    )
}
fn ldexp_impl(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let x = number::as_f64(rt, args[0])?;
    if !rt.has_type_flags(args[1], TypeFlags::INT_SUBCLASS) {
        return Err(rt.raise(
            Exc::TypeError,
            "Expected an int as second argument to ldexp.",
        ));
    }
    let e = int::to_i64(args[1]).unwrap_or_else(|| {
        if int::is_negative(args[1]) {
            i64::MIN
        } else {
            i64::MAX
        }
    });
    let e = e.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    // SAFETY: ldexp accepts all doubles and all C int exponents.
    let r = unsafe { libm::ldexp(x, e) };
    if r.is_infinite() && x.is_finite() && x != 0.0 {
        return Err(range(rt));
    }
    Ok(Value::from_f64(r))
}
fn modf(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let x = number::as_f64(rt, value)?;
    let mut integer = x;
    let fraction = if x.is_infinite() {
        0.0_f64.copysign(x)
    } else if x.is_nan() {
        x
    } else {
        // SAFETY: integer is a writable double and x is finite.
        unsafe { libm::modf(x, &raw mut integer) }
    };
    tuple::from_slice(rt, &[Value::from_f64(fraction), Value::from_f64(integer)])
}

fn nextafter(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [steps] = clinic(rt, "nextafter", args, names, 2, ["steps"])?;
    let (x, y) = pair(rt, args)?;
    if steps == Value::MISSING || steps.is_none() {
        // SAFETY: nextafter accepts every binary64 pair.
        return Ok(Value::from_f64(unsafe { libm::nextafter(x, y) }));
    }
    let steps = number::index(rt, steps)?;
    if int::is_negative(steps) {
        return Err(rt.raise(Exc::ValueError, "steps must be a non-negative integer"));
    }
    let steps = int::with_big(steps, |n| {
        if n.bits() > 64 {
            u64::MAX
        } else {
            n.iter_u64_digits().next().unwrap_or(0)
        }
    });
    let r = if steps == 0 || x.is_nan() {
        x
    } else if y.is_nan() {
        y
    } else {
        let ux = x.to_bits();
        let uy = y.to_bits();
        let sign = 1_u64 << 63;
        let ax = ux & !sign;
        let ay = uy & !sign;
        let bits = if ux == uy {
            ux
        } else if (ux ^ uy) & sign != 0 {
            if ax + ay <= steps {
                uy
            } else if ax < steps {
                (uy & sign) | (steps - ax)
            } else {
                ux - steps
            }
        } else if ax > ay {
            if ax - ay >= steps { ux - steps } else { uy }
        } else if ay - ax >= steps {
            ux + steps
        } else {
            uy
        };
        f64::from_bits(bits)
    };
    Ok(Value::from_f64(r))
}
fn ulp(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let x = number::as_f64(rt, value)?;
    if x.is_nan() {
        return Ok(Value::from_f64(x));
    }
    let x = x.abs();
    if x.is_infinite() {
        return Ok(Value::from_f64(x));
    }
    // SAFETY: nextafter accepts these finite and infinite doubles.
    let next = unsafe { libm::nextafter(x, f64::INFINITY) };
    let r = if next.is_infinite() {
        // SAFETY: nextafter accepts these doubles.
        x - unsafe { libm::nextafter(x, f64::NEG_INFINITY) }
    } else {
        next - x
    };
    Ok(Value::from_f64(r))
}
fn isclose(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let names = Gc::<tuple::Tuple>::downcast(names);
    let nk = names.map_or(0, tuple::len);
    let np = args.len() - nk;
    if args.len() > 4 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("isclose() takes at most 4 arguments ({} given)", args.len()),
        ));
    }
    if np > 2 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("isclose() takes exactly 2 positional arguments ({np} given)"),
        ));
    }
    let parameters = ["a", "b", "rel_tol", "abs_tol"];
    for (i, &parameter) in parameters.iter().enumerate().take(2).skip(np) {
        if !(0..nk)
            .any(|k| crate::module::name_is(tuple::item(names.expect("keywords"), k), parameter))
        {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "isclose() missing required argument '{}' (pos {})",
                    parameter,
                    i + 1
                ),
            ));
        }
    }
    let mut values = Value::padded::<4>(&args[..np]);
    for i in 0..nk {
        let key = tuple::item(names.expect("keywords"), i);
        let Some(index) = parameters
            .iter()
            .position(|parameter| crate::module::name_is(key, parameter))
        else {
            let key = Gc::<string::Str>::downcast(key).expect("keyword string");
            return Err(rt.raise(
                Exc::TypeError,
                format!("isclose() got an unexpected keyword argument '{}'", *key),
            ));
        };
        if index < np {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "argument for isclose() given by name ('{}') and position ({})",
                    parameters[index],
                    index + 1
                ),
            ));
        }
        values[index] = args[np + i];
    }
    let [a, b, rel, abs] = values;
    let a = number::as_f64(rt, a)?;
    let b = number::as_f64(rt, b)?;
    let rel = if rel == Value::MISSING {
        1e-9
    } else {
        number::as_f64(rt, rel)?
    };
    let abs = if abs == Value::MISSING {
        0.0
    } else {
        number::as_f64(rt, abs)?
    };
    if rel < 0.0 || abs < 0.0 {
        return Err(rt.raise(Exc::ValueError, "tolerances must be non-negative"));
    }
    if a == b {
        return Ok(Value::TRUE);
    }
    if a.is_infinite() || b.is_infinite() {
        return Ok(Value::FALSE);
    }
    let difference = (b - a).abs();
    Ok(boolean(
        difference <= (rel * b).abs() || difference <= (rel * a).abs() || difference <= abs,
    ))
}

// Nonoverlapping partials stay in fixed stack storage for typical inputs; inputs
// spread over a wide exponent range (CPython's `fsum` grows its array the same
// way) move them to the heap once the 64 inline slots are full.
struct Partials {
    inline: [f64; 64],
    spilled: Vec<f64>,
    len: usize,
}
impl Partials {
    const fn new() -> Self {
        Self {
            inline: [0.0; 64],
            spilled: Vec::new(),
            len: 0,
        }
    }

    fn values(&self) -> &[f64] {
        if self.spilled.is_empty() {
            &self.inline
        } else {
            &self.spilled
        }
    }

    fn values_mut(&mut self) -> &mut [f64] {
        if self.spilled.is_empty() {
            &mut self.inline
        } else {
            &mut self.spilled
        }
    }

    fn add(&mut self, mut x: f64) -> f64 {
        let len = self.len;
        let values = self.values_mut();
        let mut n = 0;
        for j in 0..len {
            let mut y = values[j];
            if x.abs() < y.abs() {
                core::mem::swap(&mut x, &mut y);
            }
            let hi = x + y;
            let lo = y - (hi - x);
            if lo != 0.0 {
                values[n] = lo;
                n += 1;
            }
            x = hi;
        }
        self.len = n;
        if x.is_finite() && x != 0.0 {
            if n == self.values().len() {
                if self.spilled.is_empty() {
                    self.spilled.extend_from_slice(&self.inline);
                }
                self.spilled.resize(2 * n, 0.0);
            }
            self.values_mut()[n] = x;
            self.len += 1;
        }
        x
    }

    fn finish(&self) -> f64 {
        let values = self.values();
        let mut n = self.len;
        if n == 0 {
            return 0.0;
        }
        n -= 1;
        let mut hi = values[n];
        let mut lo = 0.0;
        while n != 0 {
            let x = hi;
            n -= 1;
            let y = values[n];
            hi = x + y;
            lo = y - (hi - x);
            if lo != 0.0 {
                break;
            }
        }
        if n != 0 && ((lo < 0.0 && values[n - 1] < 0.0) || (lo > 0.0 && values[n - 1] > 0.0)) {
            let y = lo * 2.0;
            let x = hi + y;
            if x - hi == y {
                hi = x;
            }
        }
        hi
    }
}

fn fsum(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let iterator = container::iter(rt, value)?;
    let mut partials = Partials::new();
    let mut special = 0.0;
    let mut infinities = 0.0;
    while let Some(item) = container::next(rt, iterator)? {
        let x = number::as_f64(rt, item)?;
        let sum = partials.add(x);
        if !sum.is_finite() {
            if x.is_finite() {
                return Err(rt.raise(Exc::OverflowError, "intermediate overflow in fsum"));
            }
            if x.is_infinite() {
                infinities += x;
            }
            special += x;
            partials.len = 0;
        }
    }
    if special != 0.0 {
        if infinities.is_nan() {
            return Err(rt.raise(Exc::ValueError, "-inf + inf in fsum"));
        }
        return Ok(Value::from_f64(special));
    }
    Ok(Value::from_f64(partials.finish()))
}

fn prod(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [start] = clinic(rt, "prod", args, names, 1, ["start"])?;
    let mut total = if start == Value::MISSING {
        Value::int(1).expect("one")
    } else {
        start
    };
    let iterator = container::iter(rt, args[0])?;
    while let Some(item) = container::next(rt, iterator)? {
        total = number::binary_op(rt, BinOp::Mul, total, item)?;
    }
    Ok(total)
}

#[derive(Clone, Copy, Default)]
struct Double {
    hi: f64,
    lo: f64,
}
fn fast_sum(a: f64, b: f64) -> Double {
    let hi = a + b;
    Double {
        hi,
        lo: (a - hi) + b,
    }
}
fn double_sum(a: f64, b: f64) -> Double {
    let hi = a + b;
    let z = hi - a;
    Double {
        hi,
        lo: (a - (hi - z)) + (b - z),
    }
}
fn double_product(a: f64, b: f64) -> Double {
    let hi = a * b;
    // SAFETY: fma accepts every binary64 triple.
    Double {
        hi,
        // SAFETY: fma accepts every binary64 triple.
        lo: unsafe { libm::fma(a, b, -hi) },
    }
}

#[derive(Clone, Copy, Default)]
struct Triple {
    hi: f64,
    lo: f64,
    tiny: f64,
}
impl Triple {
    fn add_product(self, a: f64, b: f64) -> Self {
        let product = double_product(a, b);
        let sum = double_sum(self.hi, product.hi);
        let r1 = double_sum(self.lo, product.lo);
        let r2 = double_sum(r1.hi, sum.lo);
        Self {
            hi: sum.hi,
            lo: r2.hi,
            tiny: self.tiny + r1.lo + r2.lo,
        }
    }

    fn finish(self) -> f64 {
        let last = double_sum(self.lo, self.hi);
        self.tiny + last.lo + last.hi
    }
}

fn sumprod_impl(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    // All Python values here are fixed native-stack locals (conservative roots).
    let p = container::iter(rt, args[0])?;
    let q = container::iter(rt, args[1])?;
    let mut total = Value::int(0).expect("zero");
    let mut int_enabled = true;
    let mut int_total = 0_i64;
    let mut int_in_use = false;
    let mut float_enabled = true;
    let mut float_total = Triple::default();
    let mut float_in_use = false;
    loop {
        let a = container::next(rt, p)?;
        let b = container::next(rt, q)?;
        if a.is_some() != b.is_some() {
            return Err(rt.raise(Exc::ValueError, "Inputs are not the same length"));
        }
        if int_enabled {
            if let (Some(a), Some(b)) = (a, b)
                && rt.is_exact(a, objects::BuiltinType::Int)
                && rt.is_exact(b, objects::BuiltinType::Int)
                && let Some(sum) = int::to_i64(a)
                    .zip(int::to_i64(b))
                    .and_then(|(a, b)| a.checked_mul(b))
                    .and_then(|product| int_total.checked_add(product))
            {
                int_total = sum;
                int_in_use = true;
                continue;
            }
            int_enabled = false;
            if int_in_use {
                let term = int::from_i64(rt, int_total)?;
                total = number::binary_op(rt, BinOp::Add, total, term)?;
            }
        }
        if float_enabled {
            if let (Some(a), Some(b)) = (a, b) {
                let pair = if a.is_float() && b.is_float() {
                    Some((a.as_f64(), b.as_f64()))
                } else if a.is_float() && (rt.is_exact(b, objects::BuiltinType::Int) || b.is_bool())
                {
                    match int::to_f64(rt, b) {
                        Ok(b) => Some((a.as_f64(), b)),
                        Err(_) if rt.catch(Exc::OverflowError) => None,
                        Err(error) => return Err(error),
                    }
                } else if b.is_float() && (rt.is_exact(a, objects::BuiltinType::Int) || a.is_bool())
                {
                    match int::to_f64(rt, a) {
                        Ok(a) => Some((a, b.as_f64())),
                        Err(_) if rt.catch(Exc::OverflowError) => None,
                        Err(error) => return Err(error),
                    }
                } else {
                    None
                };
                if let Some((a, b)) = pair {
                    let next = float_total.add_product(a, b);
                    if next.hi.is_finite() {
                        float_total = next;
                        float_in_use = true;
                        continue;
                    }
                }
            }
            float_enabled = false;
            if float_in_use {
                total = number::binary_op(
                    rt,
                    BinOp::Add,
                    total,
                    Value::from_f64(float_total.finish()),
                )?;
            }
        }
        let (Some(a), Some(b)) = (a, b) else {
            return Ok(total);
        };
        let term = number::binary_op(rt, BinOp::Mul, a, b)?;
        total = number::binary_op(rt, BinOp::Add, total, term)?;
    }
}

// Algorithm from CPython 3.14's vector_norm: power-of-two scaling, error-free
// squaring/addition, followed by one differential correction to the root.
fn vector_norm(values: &mut [f64]) -> f64 {
    let mut maximum = 0.0_f64;
    let mut nan = false;
    for &x in values.iter() {
        maximum = maximum.max(x.abs());
        nan |= x.is_nan();
    }
    if maximum.is_infinite() {
        return maximum;
    }
    if nan {
        return f64::NAN;
    }
    if maximum == 0.0 || values.len() <= 1 {
        return maximum;
    }
    let mut exponent = 0;
    // SAFETY: exponent points to a writable C int.
    unsafe { libm::frexp(maximum, &raw mut exponent) };
    if exponent < -1023 {
        for x in values.iter_mut() {
            *x /= f64::MIN_POSITIVE;
        }
        return f64::MIN_POSITIVE * vector_norm(values);
    }
    // SAFETY: exponent is in the finite binary64 exponent range.
    let scale = unsafe { libm::ldexp(1.0, -exponent) };
    let mut csum = 1.0;
    let mut frac1 = 0.0;
    let mut frac2 = 0.0;
    for &x in values.iter() {
        let x = x * scale;
        let product = double_product(x, x);
        let sum = fast_sum(csum, product.hi);
        csum = sum.hi;
        frac1 += product.lo;
        frac2 += sum.lo;
    }
    // SAFETY: the compensated sum of squares is nonnegative.
    let mut h = unsafe { libm::sqrt(csum - 1.0 + (frac1 + frac2)) };
    let product = double_product(-h, h);
    let sum = fast_sum(csum, product.hi);
    csum = sum.hi;
    frac1 += product.lo;
    frac2 += sum.lo;
    let correction = csum - 1.0 + (frac1 + frac2);
    h += correction / (2.0 * h);
    h / scale
}

fn with_coordinates<R>(count: usize, body: impl FnOnce(&mut [f64]) -> R) -> R {
    let mut stack = [0.0; 16];
    if count <= stack.len() {
        body(&mut stack[..count])
    } else {
        body(&mut vec![0.0; count])
    }
}

fn hypot_impl(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    with_coordinates(args.len(), |values| {
        for (value, &argument) in values.iter_mut().zip(args) {
            *value = number::as_f64(rt, argument)?.abs();
        }
        Ok(Value::from_f64(vector_norm(values)))
    })
}
fn dist_impl(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let tuple_type = rt.ty(objects::BuiltinType::Tuple).value(rt);
    let p = if Gc::<tuple::Tuple>::downcast(args[0]).is_some() {
        args[0]
    } else {
        rt.call(tuple_type, &[args[0]])?
    };
    let q = if Gc::<tuple::Tuple>::downcast(args[1]).is_some() {
        args[1]
    } else {
        rt.call(tuple_type, &[args[1]])?
    };
    let p = Gc::<tuple::Tuple>::downcast(p).expect("tuple conversion");
    let q = Gc::<tuple::Tuple>::downcast(q).expect("tuple conversion");
    let count = tuple::len(p);
    if count != tuple::len(q) {
        return Err(rt.raise(
            Exc::ValueError,
            "both points must have the same number of dimensions",
        ));
    }
    with_coordinates(count, |values| {
        for (i, value) in values.iter_mut().enumerate() {
            let a = number::as_f64(rt, tuple::item(p, i))?;
            let b = number::as_f64(rt, tuple::item(q, i))?;
            *value = (a - b).abs();
        }
        Ok(Value::from_f64(vector_norm(values)))
    })
}

// CPython's Lanczos coefficients and evaluation order, rather than tgamma/lgamma
// from libm (whose MacOS results differ by several ulps for common arguments).
const LANCZOS_G: f64 = 6.02468004077673;
const LANCZOS_G_MINUS_HALF: f64 = 5.52468004077673;
const LANCZOS_NUM: [f64; 13] = [
    23531376880.41076,
    42919803642.6491,
    35711959237.35567,
    17921034426.03721,
    6039542586.352028,
    1439720407.3117216,
    248874557.86205417,
    31426415.585400194,
    2876370.6289353725,
    186056.26539522348,
    8071.672002365816,
    210.82427775157936,
    2.5066282746310002,
];
const LANCZOS_DEN: [f64; 13] = [
    0.0,
    39916800.0,
    120543840.0,
    150917976.0,
    105258076.0,
    45995730.0,
    13339535.0,
    2637558.0,
    357423.0,
    32670.0,
    1925.0,
    66.0,
    1.0,
];
const GAMMA_INTEGRAL: [f64; 23] = [
    1.0,
    1.0,
    2.0,
    6.0,
    24.0,
    120.0,
    720.0,
    5040.0,
    40320.0,
    362880.0,
    3628800.0,
    39916800.0,
    479001600.0,
    6227020800.0,
    87178291200.0,
    1307674368000.0,
    20922789888000.0,
    355687428096000.0,
    6402373705728000.0,
    121645100408832000.0,
    2432902008176640000.0,
    51090942171709440000.0,
    1124000727777607680000.0,
];
/// `a * b + c` as the oracle's clang compiles it: fused into one rounding on arm64, where
/// clang contracts it, and rounded twice on x86-64, whose baseline has no FMA instruction.
#[inline]
fn contracted(a: f64, b: f64, c: f64) -> f64 {
    if cfg!(target_arch = "aarch64") {
        // SAFETY: fma accepts every triple of doubles.
        unsafe { libm::fma(a, b, c) }
    } else {
        a * b + c
    }
}

fn lanczos_sum(x: f64) -> f64 {
    let mut numerator = 0.0;
    let mut denominator = 0.0;
    if x < 5.0 {
        for i in (0..13).rev() {
            // Clang contracts these polynomial steps on arm64 (`contracted`).
            numerator = contracted(numerator, x, LANCZOS_NUM[i]);
            denominator = contracted(denominator, x, LANCZOS_DEN[i]);
        }
    } else {
        for i in 0..13 {
            numerator = numerator / x + LANCZOS_NUM[i];
            denominator = denominator / x + LANCZOS_DEN[i];
        }
    }
    numerator / denominator
}
fn sinpi(x: f64) -> f64 {
    // SAFETY: only finite arguments reach this helper.
    let y = unsafe { libm::fmod(x.abs(), 2.0) };
    // SAFETY: each argument below is finite.
    let r = unsafe {
        match (2.0 * y).round() as i32 {
            0 => libm::sin(core::f64::consts::PI * y),
            1 => libm::cos(core::f64::consts::PI * (y - 0.5)),
            2 => libm::sin(core::f64::consts::PI * (1.0 - y)),
            3 => -libm::cos(core::f64::consts::PI * (y - 1.5)),
            _ => libm::sin(core::f64::consts::PI * (y - 2.0)),
        }
    };
    1.0_f64.copysign(x) * r
}
fn gamma(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let x = number::as_f64(rt, value)?;
    if x.is_nan() || x == f64::INFINITY {
        return Ok(Value::from_f64(x));
    }
    if x == f64::NEG_INFINITY || (x <= 0.0 && x == x.floor()) {
        return Err(input_error(
            rt,
            "expected a noninteger or positive integer",
            x,
        ));
    }
    if x == x.floor() && x <= 23.0 {
        return Ok(Value::from_f64(GAMMA_INTEGRAL[x as usize - 1]));
    }
    let a = x.abs();
    let r = if a < 1e-20 {
        1.0 / x
    } else if a > 200.0 {
        if x < 0.0 {
            0.0 / sinpi(x)
        } else {
            f64::INFINITY
        }
    } else {
        let y = a + LANCZOS_G_MINUS_HALF;
        let mut z = if a > LANCZOS_G_MINUS_HALF {
            (y - a) - LANCZOS_G_MINUS_HALF
        } else {
            (y - LANCZOS_G_MINUS_HALF) - a
        };
        z = z * LANCZOS_G / y;
        // SAFETY: y and a are positive finite doubles.
        unsafe {
            if x < 0.0 {
                let mut r = -core::f64::consts::PI / sinpi(a) / a * libm::exp(y) / lanczos_sum(a);
                r = contracted(-z, r, r);
                if a < 140.0 {
                    r /= libm::pow(y, a - 0.5);
                } else {
                    let root_power = libm::pow(y, a / 2.0 - 0.25);
                    r /= root_power;
                    r /= root_power;
                }
                r
            } else {
                let mut r = lanczos_sum(a) / libm::exp(y);
                r = contracted(z, r, r);
                if a < 140.0 {
                    r *= libm::pow(y, a - 0.5);
                } else {
                    let root_power = libm::pow(y, a / 2.0 - 0.25);
                    r *= root_power;
                    r *= root_power;
                }
                r
            }
        }
    };
    if r.is_infinite() {
        return Err(range(rt));
    }
    Ok(Value::from_f64(r))
}
fn lgamma(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let x = number::as_f64(rt, value)?;
    if x.is_nan() {
        return Ok(Value::from_f64(x));
    }
    if x.is_infinite() {
        return Ok(Value::from_f64(f64::INFINITY));
    }
    if x == x.floor() && x <= 2.0 {
        if x <= 0.0 {
            return Err(input_error(
                rt,
                "expected a noninteger or positive integer",
                x,
            ));
        }
        return Ok(Value::from_f64(0.0));
    }
    let a = x.abs();
    // SAFETY: every logarithm input is positive.
    let r = unsafe {
        if a < 1e-20 {
            -libm::log(a)
        } else {
            let mut r = libm::log(lanczos_sum(a)) - LANCZOS_G;
            r = contracted(a - 0.5, libm::log(a + LANCZOS_G - 0.5) - 1.0, r);
            if x < 0.0 {
                r = 1.1447298858494002 - libm::log(sinpi(a).abs()) - libm::log(a) - r;
            }
            r
        }
    };
    if r.is_infinite() {
        return Err(range(rt));
    }
    Ok(Value::from_f64(r))
}

/// A one-argument positional-only function whose arity errors name `module.name`.
macro_rules! one_arg {
    ($name:literal, $function:ident) => {
        one_arg!("math", $name, $function)
    };
    ($module:literal, $name:literal, $function:ident) => {
        MethodDef::method(
            $name,
            NativeFn::Keywords(|rt, this, args, names| {
                if Gc::<tuple::Tuple>::downcast(names).is_some_and(|names| tuple::len(names) != 0) {
                    return Err(rt.raise(
                        Exc::TypeError,
                        concat!($module, ".", $name, "() takes no keyword arguments"),
                    ));
                }
                if args.len() != 1 {
                    return Err(rt.raise(
                        Exc::TypeError,
                        format!(
                            concat!(
                                $module,
                                ".",
                                $name,
                                "() takes exactly one argument ({} given)"
                            ),
                            args.len()
                        ),
                    ));
                }
                $function(rt, this, args[0])
            }),
        )
    };
}
pub(super) use one_arg;

// Leaf declarations (`MethodDef::as_leaf_when`, ADR 0223). On immediate `int`s and `float`s
// the functions convert without `__float__`, `__index__` or the rounding dunders and raise
// lazily (`ValueError`, `OverflowError`); a result may be a new `int` or tuple. Functions of
// iterables (`dist`, `fsum`, `prod`, `sumprod`) and of three arguments (`fma`) stay generic;
// the intrinsics answer inline first.

/// What the leaves may do: allocate a result, raise.
pub(super) const LEAF_EFFECTS: SigEffects = SigEffects::ALLOCATES.union(SigEffects::THROWS);
/// One number.
const NUMBER: &[LeafArg] = &[LeafArg::Number];
/// Two numbers.
const NUMBERS: &[LeafArg] = &[LeafArg::Number, LeafArg::Number];

static METHODS: &[MethodDef] = &[
    one_arg!("acos", acos).as_leaf_when(LEAF_EFFECTS, NUMBER),
    one_arg!("acosh", acosh).as_leaf_when(LEAF_EFFECTS, NUMBER),
    one_arg!("asin", asin).as_leaf_when(LEAF_EFFECTS, NUMBER),
    one_arg!("asinh", asinh).as_leaf_when(LEAF_EFFECTS, NUMBER),
    one_arg!("atan", atan).as_leaf_when(LEAF_EFFECTS, NUMBER),
    MethodDef::method("atan2", NativeFn::Keywords(atan2)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    one_arg!("atanh", atanh).as_leaf_when(LEAF_EFFECTS, NUMBER),
    one_arg!("cbrt", cbrt).as_leaf_when(LEAF_EFFECTS, NUMBER),
    one_arg!("ceil", ceil).as_intrinsic(Intrinsic::Math).as_leaf_when(LEAF_EFFECTS, NUMBER),
    MethodDef::method("copysign", NativeFn::Keywords(copysign)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    one_arg!("cos", cos).as_intrinsic(Intrinsic::Math).as_leaf_when(LEAF_EFFECTS, NUMBER),
    one_arg!("cosh", cosh).as_leaf_when(LEAF_EFFECTS, NUMBER),
    one_arg!("degrees", degrees).as_leaf_when(LEAF_EFFECTS, NUMBER),
    MethodDef::method("dist", NativeFn::Keywords(dist)),
    one_arg!("erf", erf).as_leaf_when(LEAF_EFFECTS, NUMBER),
    one_arg!("erfc", erfc).as_leaf_when(LEAF_EFFECTS, NUMBER),
    one_arg!("exp", exp).as_leaf_when(LEAF_EFFECTS, NUMBER),
    one_arg!("exp2", exp2).as_leaf_when(LEAF_EFFECTS, NUMBER),
    one_arg!("expm1", expm1).as_leaf_when(LEAF_EFFECTS, NUMBER),
    one_arg!("fabs", fabs).as_intrinsic(Intrinsic::Math).as_leaf_when(LEAF_EFFECTS, NUMBER),
    one_arg!("floor", floor).as_intrinsic(Intrinsic::Math).as_leaf_when(LEAF_EFFECTS, NUMBER),
    MethodDef::method("fma", NativeFn::Keywords(fma)).as_intrinsic(Intrinsic::Math),
    MethodDef::method("fmax", NativeFn::Keywords(fmax)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("fmod", NativeFn::Keywords(fmod)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("fmin", NativeFn::Keywords(fmin)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    one_arg!("frexp", frexp).as_leaf_when(LEAF_EFFECTS, NUMBER),
    one_arg!("fsum", fsum),
    one_arg!("gamma", gamma).as_leaf_when(LEAF_EFFECTS, NUMBER),
    MethodDef::method("hypot", NativeFn::Keywords(hypot)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("isclose", NativeFn::Keywords(isclose)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    predicates::is_finite::PY.as_intrinsic(Intrinsic::IsFinite),
    one_arg!("isnormal", isnormal).as_leaf_when(LEAF_EFFECTS, NUMBER),
    one_arg!("issubnormal", issubnormal).as_leaf_when(LEAF_EFFECTS, NUMBER),
    one_arg!("isinf", isinf).as_leaf_when(LEAF_EFFECTS, NUMBER),
    predicates::is_nan::PY.as_intrinsic(Intrinsic::IsNan),
    MethodDef::method("ldexp", NativeFn::Keywords(ldexp))
        .as_leaf_when(LEAF_EFFECTS, &[LeafArg::Number, LeafArg::INT]),
    one_arg!("lgamma", lgamma).as_leaf_when(LEAF_EFFECTS, NUMBER),
    MethodDef::method("log", NativeFn::Keywords(log)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    one_arg!("log10", log10).as_leaf_when(LEAF_EFFECTS, NUMBER),
    one_arg!("log1p", log1p).as_leaf_when(LEAF_EFFECTS, NUMBER),
    one_arg!("log2", log2).as_leaf_when(LEAF_EFFECTS, NUMBER),
    one_arg!("modf", modf).as_leaf_when(LEAF_EFFECTS, NUMBER),
    MethodDef::method("nextafter", NativeFn::Keywords(nextafter)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("pow", NativeFn::Keywords(pow)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("prod", NativeFn::Keywords(prod)),
    one_arg!("radians", radians).as_leaf_when(LEAF_EFFECTS, NUMBER),
    MethodDef::method("remainder", NativeFn::Keywords(remainder)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    one_arg!("signbit", signbit).as_leaf_when(LEAF_EFFECTS, NUMBER),
    one_arg!("sin", sin).as_intrinsic(Intrinsic::Math).as_leaf_when(LEAF_EFFECTS, NUMBER),
    one_arg!("sinh", sinh).as_leaf_when(LEAF_EFFECTS, NUMBER),
    one_arg!("sqrt", sqrt).as_intrinsic(Intrinsic::Math).as_leaf_when(LEAF_EFFECTS, NUMBER),
    MethodDef::method("sumprod", NativeFn::Keywords(sumprod)),
    one_arg!("tan", tan).as_leaf_when(LEAF_EFFECTS, NUMBER),
    one_arg!("tanh", tanh).as_leaf_when(LEAF_EFFECTS, NUMBER),
    one_arg!("trunc", trunc).as_intrinsic(Intrinsic::Math).as_leaf_when(LEAF_EFFECTS, NUMBER),
    one_arg!("ulp", ulp).as_leaf_when(LEAF_EFFECTS, NUMBER),
];

/// Builds the complete native `math` module. No private types or global state are needed.
///
/// The integer functions are the objects of `_math_integer`, which is imported here and
/// also published as the `integer` attribute and as `sys.modules["math.integer"]`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let name = objects::intern::intern_static(&mut vm.rt, "math")?;
    let object = vm::module::new(&mut vm.rt, name)?;
    let module = object.value(&vm.rt);
    let doc = string::from_str(
        &mut vm.rt,
        "This module provides access to the mathematical functions\ndefined by the C standard.",
    )?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for (name, x) in [
        ("pi", core::f64::consts::PI),
        ("e", core::f64::consts::E),
        ("tau", core::f64::consts::TAU),
        ("inf", f64::INFINITY),
        ("nan", f64::NAN),
    ] {
        crate::module::add(vm, module, name, Value::from_f64(x))?;
    }
    for definition in METHODS {
        crate::module::native(&mut vm.rt, module, definition)?;
    }
    let integer_name = objects::intern::intern_static(&mut vm.rt, "_math_integer")?;
    let integer = vm::import::import_name(
        vm,
        integer_name,
        Value::NONE,
        Value::NONE,
        Value::NONE,
        Value::int(0).expect("zero"),
    )?;
    for name in super::math_integer::NAMES {
        let function = crate::module::get(&mut vm.rt, integer, name)?.ok_or_else(|| {
            vm.rt.raise(
                Exc::ImportError,
                format!("cannot import name '{name}' from 'math.integer'"),
            )
        })?;
        crate::module::add(vm, module, name, function)?;
    }
    crate::module::add(vm, module, "integer", integer)?;
    let modules = Gc::<objects::dict::Dict>::exact(vm.modules()).expect("sys.modules installed");
    let key = objects::intern::intern_static(&mut vm.rt, "math.integer")?;
    objects::dict::setitem(&mut vm.rt, modules, key, integer)?;
    Ok(module)
}
