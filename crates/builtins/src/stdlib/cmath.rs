//! The native `cmath` module, a faithful port of `CPython` 3.14's `Modules/cmathmodule.c`.
//!
//! Results are bit-identical to the reference builds (macOS arm64, Linux x86-64). Two details
//! matter for that: every transcendental call goes to the platform C math library (Rust's own
//! `asinh`, for example, rounds differently), and `CPython` is compiled by clang with
//! `-ffp-contract=on`, which on arm64 fuses `a*b + c` and `a*b - c` inside one C expression
//! into a single fused multiply-add (the left product when both operands are products); the
//! x86-64 baseline has no FMA, so nothing is fused there. Those expressions are written here
//! with [`fused`] in exactly the fused positions; everything else is evaluated unfused, as in
//! C. The C `errno` protocol is modelled by [`Errno`], threaded through each function as the
//! C code sets and clears it.

use core::f64::consts::{E, LN_2, LN_10, PI, TAU};

use abi::Value;
use objects::{Exc, Gc, MethodDef, NativeFn, PyResult, Rt, complex, number, string, tuple};
use vm::VmThread;

/// Safe wrappers over the shared platform C math-library declarations in
/// `super::math::libm` (one `extern` block per crate keeps the signatures identical).
macro_rules! libm_wrappers {
    ($($name:ident($($argument:ident: $type:ty),*);)*) => {$(
        fn $name($($argument: $type),*) -> f64 {
            // SAFETY: the C math-library function `CPython` itself calls takes and returns
            // plain values, accepts every input and touches no memory.
            unsafe { super::math::libm::$name($($argument),*) }
        }
    )*};
}

libm_wrappers! {
    atan2(y: f64, x: f64);
    hypot(x: f64, y: f64);
    log(x: f64);
    log1p(x: f64);
    asinh(x: f64);
    cos(x: f64);
    sin(x: f64);
    cosh(x: f64);
    sinh(x: f64);
    exp(x: f64);
    tan(x: f64);
    tanh(x: f64);
    sqrt(x: f64);
    ldexp(x: f64, exponent: libc::c_int);
}

/// The C `errno` values the module distinguishes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Errno {
    /// `errno == 0`.
    Clear,
    /// `EDOM`: `ValueError("math domain error")`.
    Domain,
    /// `ERANGE`: `OverflowError("math range error")`.
    Range,
}

#[derive(Clone, Copy)]
struct C {
    re: f64,
    im: f64,
}

/// `a * b + c` as the oracle's clang compiles a contractible C expression: one fused rounding
/// on arm64, two on x86-64.
#[inline]
fn fused(a: f64, b: f64, c: f64) -> f64 {
    if cfg!(target_arch = "aarch64") {
        a.mul_add(b, c)
    } else {
        a * b + c
    }
}

const fn c(re: f64, im: f64) -> C {
    C { re, im }
}

const INF: f64 = f64::INFINITY;
const N: f64 = f64::NAN;
/// An unlikely placeholder for table entries that finite inputs never select.
const U: f64 = -9.542631940771103e33;
const P: f64 = PI;
const P14: f64 = 0.25 * PI;
const P12: f64 = 0.5 * PI;
const P34: f64 = 0.75 * PI;
const DBL_MIN: f64 = f64::MIN_POSITIVE;
const DBL_MANT_DIG: i32 = 53;
const CM_LARGE_DOUBLE: f64 = f64::MAX / 4.;
/// `2*(DBL_MANT_DIG/2) + 1`.
const CM_SCALE_UP: i32 = 2 * (DBL_MANT_DIG / 2) + 1;
/// `-(CM_SCALE_UP+1)/2`.
const CM_SCALE_DOWN: i32 = -(CM_SCALE_UP + 1) / 2;

fn cm_sqrt_large_double() -> f64 {
    sqrt(CM_LARGE_DOUBLE)
}

fn cm_log_large_double() -> f64 {
    log(CM_LARGE_DOUBLE)
}

fn cm_sqrt_dbl_min() -> f64 {
    sqrt(DBL_MIN)
}

/// `special_type`: the row/column of a special-value table.
fn special_type(d: f64) -> usize {
    if d.is_finite() {
        match (d != 0., 1f64.copysign(d) == 1.) {
            (true, true) => 4,
            (true, false) => 1,
            (false, true) => 3,
            (false, false) => 2,
        }
    } else if d.is_nan() {
        6
    } else if 1f64.copysign(d) == 1. {
        5
    } else {
        0
    }
}

type Table = [[C; 7]; 7];

/// `SPECIAL_VALUE`: the table entry when either part is not finite.
fn special(z: C, table: &Table) -> Option<(C, Errno)> {
    (!z.re.is_finite() || !z.im.is_finite())
        .then(|| (table[special_type(z.re)][special_type(z.im)], Errno::Clear))
}

#[rustfmt::skip]
static ACOS_SPECIAL: Table = [
    [c(P34, INF), c(P, INF), c(P, INF), c(P, -INF), c(P, -INF), c(P34, -INF), c(N, INF)],
    [c(P12, INF), c(U, U), c(U, U), c(U, U), c(U, U), c(P12, -INF), c(N, N)],
    [c(P12, INF), c(U, U), c(P12, 0.), c(P12, -0.), c(U, U), c(P12, -INF), c(P12, N)],
    [c(P12, INF), c(U, U), c(P12, 0.), c(P12, -0.), c(U, U), c(P12, -INF), c(P12, N)],
    [c(P12, INF), c(U, U), c(U, U), c(U, U), c(U, U), c(P12, -INF), c(N, N)],
    [c(P14, INF), c(0., INF), c(0., INF), c(0., -INF), c(0., -INF), c(P14, -INF), c(N, INF)],
    [c(N, INF), c(N, N), c(N, N), c(N, N), c(N, N), c(N, -INF), c(N, N)],
];

#[rustfmt::skip]
static ACOSH_SPECIAL: Table = [
    [c(INF, -P34), c(INF, -P), c(INF, -P), c(INF, P), c(INF, P), c(INF, P34), c(INF, N)],
    [c(INF, -P12), c(U, U), c(U, U), c(U, U), c(U, U), c(INF, P12), c(N, N)],
    [c(INF, -P12), c(U, U), c(0., -P12), c(0., P12), c(U, U), c(INF, P12), c(N, P12)],
    [c(INF, -P12), c(U, U), c(0., -P12), c(0., P12), c(U, U), c(INF, P12), c(N, P12)],
    [c(INF, -P12), c(U, U), c(U, U), c(U, U), c(U, U), c(INF, P12), c(N, N)],
    [c(INF, -P14), c(INF, -0.), c(INF, -0.), c(INF, 0.), c(INF, 0.), c(INF, P14), c(INF, N)],
    [c(INF, N), c(N, N), c(N, N), c(N, N), c(N, N), c(INF, N), c(N, N)],
];

#[rustfmt::skip]
static ASINH_SPECIAL: Table = [
    [c(-INF, -P14), c(-INF, -0.), c(-INF, -0.), c(-INF, 0.), c(-INF, 0.), c(-INF, P14), c(-INF, N)],
    [c(-INF, -P12), c(U, U), c(U, U), c(U, U), c(U, U), c(-INF, P12), c(N, N)],
    [c(-INF, -P12), c(U, U), c(-0., -0.), c(-0., 0.), c(U, U), c(-INF, P12), c(N, N)],
    [c(INF, -P12), c(U, U), c(0., -0.), c(0., 0.), c(U, U), c(INF, P12), c(N, N)],
    [c(INF, -P12), c(U, U), c(U, U), c(U, U), c(U, U), c(INF, P12), c(N, N)],
    [c(INF, -P14), c(INF, -0.), c(INF, -0.), c(INF, 0.), c(INF, 0.), c(INF, P14), c(INF, N)],
    [c(INF, N), c(N, N), c(N, -0.), c(N, 0.), c(N, N), c(INF, N), c(N, N)],
];

#[rustfmt::skip]
static ATANH_SPECIAL: Table = [
    [c(-0., -P12), c(-0., -P12), c(-0., -P12), c(-0., P12), c(-0., P12), c(-0., P12), c(-0., N)],
    [c(-0., -P12), c(U, U), c(U, U), c(U, U), c(U, U), c(-0., P12), c(N, N)],
    [c(-0., -P12), c(U, U), c(-0., -0.), c(-0., 0.), c(U, U), c(-0., P12), c(-0., N)],
    [c(0., -P12), c(U, U), c(0., -0.), c(0., 0.), c(U, U), c(0., P12), c(0., N)],
    [c(0., -P12), c(U, U), c(U, U), c(U, U), c(U, U), c(0., P12), c(N, N)],
    [c(0., -P12), c(0., -P12), c(0., -P12), c(0., P12), c(0., P12), c(0., P12), c(0., N)],
    [c(0., -P12), c(N, N), c(N, N), c(N, N), c(N, N), c(0., P12), c(N, N)],
];

#[rustfmt::skip]
static COSH_SPECIAL: Table = [
    [c(INF, N), c(U, U), c(INF, 0.), c(INF, -0.), c(U, U), c(INF, N), c(INF, N)],
    [c(N, N), c(U, U), c(U, U), c(U, U), c(U, U), c(N, N), c(N, N)],
    [c(N, 0.), c(U, U), c(1., 0.), c(1., -0.), c(U, U), c(N, 0.), c(N, 0.)],
    [c(N, 0.), c(U, U), c(1., -0.), c(1., 0.), c(U, U), c(N, 0.), c(N, 0.)],
    [c(N, N), c(U, U), c(U, U), c(U, U), c(U, U), c(N, N), c(N, N)],
    [c(INF, N), c(U, U), c(INF, -0.), c(INF, 0.), c(U, U), c(INF, N), c(INF, N)],
    [c(N, N), c(N, N), c(N, 0.), c(N, 0.), c(N, N), c(N, N), c(N, N)],
];

#[rustfmt::skip]
static EXP_SPECIAL: Table = [
    [c(0., 0.), c(U, U), c(0., -0.), c(0., 0.), c(U, U), c(0., 0.), c(0., 0.)],
    [c(N, N), c(U, U), c(U, U), c(U, U), c(U, U), c(N, N), c(N, N)],
    [c(N, N), c(U, U), c(1., -0.), c(1., 0.), c(U, U), c(N, N), c(N, N)],
    [c(N, N), c(U, U), c(1., -0.), c(1., 0.), c(U, U), c(N, N), c(N, N)],
    [c(N, N), c(U, U), c(U, U), c(U, U), c(U, U), c(N, N), c(N, N)],
    [c(INF, N), c(U, U), c(INF, -0.), c(INF, 0.), c(U, U), c(INF, N), c(INF, N)],
    [c(N, N), c(N, N), c(N, -0.), c(N, 0.), c(N, N), c(N, N), c(N, N)],
];

#[rustfmt::skip]
static LOG_SPECIAL: Table = [
    [c(INF, -P34), c(INF, -P), c(INF, -P), c(INF, P), c(INF, P), c(INF, P34), c(INF, N)],
    [c(INF, -P12), c(U, U), c(U, U), c(U, U), c(U, U), c(INF, P12), c(N, N)],
    [c(INF, -P12), c(U, U), c(-INF, -P), c(-INF, P), c(U, U), c(INF, P12), c(N, N)],
    [c(INF, -P12), c(U, U), c(-INF, -0.), c(-INF, 0.), c(U, U), c(INF, P12), c(N, N)],
    [c(INF, -P12), c(U, U), c(U, U), c(U, U), c(U, U), c(INF, P12), c(N, N)],
    [c(INF, -P14), c(INF, -0.), c(INF, -0.), c(INF, 0.), c(INF, 0.), c(INF, P14), c(INF, N)],
    [c(INF, N), c(N, N), c(N, N), c(N, N), c(N, N), c(INF, N), c(N, N)],
];

#[rustfmt::skip]
static SINH_SPECIAL: Table = [
    [c(INF, N), c(U, U), c(-INF, -0.), c(-INF, 0.), c(U, U), c(INF, N), c(INF, N)],
    [c(N, N), c(U, U), c(U, U), c(U, U), c(U, U), c(N, N), c(N, N)],
    [c(0., N), c(U, U), c(-0., -0.), c(-0., 0.), c(U, U), c(0., N), c(0., N)],
    [c(0., N), c(U, U), c(0., -0.), c(0., 0.), c(U, U), c(0., N), c(0., N)],
    [c(N, N), c(U, U), c(U, U), c(U, U), c(U, U), c(N, N), c(N, N)],
    [c(INF, N), c(U, U), c(INF, -0.), c(INF, 0.), c(U, U), c(INF, N), c(INF, N)],
    [c(N, N), c(N, N), c(N, -0.), c(N, 0.), c(N, N), c(N, N), c(N, N)],
];

#[rustfmt::skip]
static SQRT_SPECIAL: Table = [
    [c(INF, -INF), c(0., -INF), c(0., -INF), c(0., INF), c(0., INF), c(INF, INF), c(N, INF)],
    [c(INF, -INF), c(U, U), c(U, U), c(U, U), c(U, U), c(INF, INF), c(N, N)],
    [c(INF, -INF), c(U, U), c(0., -0.), c(0., 0.), c(U, U), c(INF, INF), c(N, N)],
    [c(INF, -INF), c(U, U), c(0., -0.), c(0., 0.), c(U, U), c(INF, INF), c(N, N)],
    [c(INF, -INF), c(U, U), c(U, U), c(U, U), c(U, U), c(INF, INF), c(N, N)],
    [c(INF, -INF), c(INF, -0.), c(INF, -0.), c(INF, 0.), c(INF, 0.), c(INF, INF), c(INF, N)],
    [c(INF, -INF), c(N, N), c(N, N), c(N, N), c(N, N), c(INF, INF), c(N, N)],
];

#[rustfmt::skip]
static TANH_SPECIAL: Table = [
    [c(-1., 0.), c(U, U), c(-1., -0.), c(-1., 0.), c(U, U), c(-1., 0.), c(-1., 0.)],
    [c(N, N), c(U, U), c(U, U), c(U, U), c(U, U), c(N, N), c(N, N)],
    [c(-0.0, N), c(U, U), c(-0., -0.), c(-0., 0.), c(U, U), c(-0.0, N), c(-0., N)],
    [c(0.0, N), c(U, U), c(0., -0.), c(0., 0.), c(U, U), c(0.0, N), c(0., N)],
    [c(N, N), c(U, U), c(U, U), c(U, U), c(U, U), c(N, N), c(N, N)],
    [c(1., 0.), c(U, U), c(1., -0.), c(1., 0.), c(U, U), c(1., 0.), c(1., 0.)],
    [c(N, N), c(N, N), c(N, -0.), c(N, 0.), c(N, N), c(N, N), c(N, N)],
];

#[rustfmt::skip]
static RECT_SPECIAL: Table = [
    [c(INF, N), c(U, U), c(-INF, 0.), c(-INF, -0.), c(U, U), c(INF, N), c(INF, N)],
    [c(N, N), c(U, U), c(U, U), c(U, U), c(U, U), c(N, N), c(N, N)],
    [c(0., 0.), c(U, U), c(-0., 0.), c(-0., -0.), c(U, U), c(0., 0.), c(0., 0.)],
    [c(0., 0.), c(U, U), c(0., -0.), c(0., 0.), c(U, U), c(0., 0.), c(0., 0.)],
    [c(N, N), c(U, U), c(U, U), c(U, U), c(U, U), c(N, N), c(N, N)],
    [c(INF, N), c(U, U), c(INF, -0.), c(INF, 0.), c(U, U), c(INF, N), c(INF, N)],
    [c(N, N), c(N, N), c(N, 0.), c(N, 0.), c(N, N), c(N, N), c(N, N)],
];

/// `_Py_log1p`: `log1p` that keeps the sign of zero.
fn m_log1p(x: f64) -> f64 {
    if x == 0. { x } else { log1p(x) }
}

fn neg(z: C) -> C {
    c(-z.re, -z.im)
}

fn c_acos(z: C) -> (C, Errno) {
    if let Some(result) = special(z, &ACOS_SPECIAL) {
        return result;
    }
    let r = if z.re.abs() > CM_LARGE_DOUBLE || z.im.abs() > CM_LARGE_DOUBLE {
        c(
            atan2(z.im.abs(), z.re),
            -(log(hypot(z.re / 2., z.im / 2.)) + LN_2 * 2.).copysign(z.im),
        )
    } else {
        let (s1, _) = c_sqrt(c(1. - z.re, -z.im));
        let (s2, _) = c_sqrt(c(1. + z.re, z.im));
        c(
            2. * atan2(s1.re, s2.re),
            asinh(fused(s2.re, s1.im, -(s2.im * s1.re))),
        )
    };
    (r, Errno::Clear)
}

fn c_acosh(z: C) -> (C, Errno) {
    if let Some(result) = special(z, &ACOSH_SPECIAL) {
        return result;
    }
    let r = if z.re.abs() > CM_LARGE_DOUBLE || z.im.abs() > CM_LARGE_DOUBLE {
        c(
            log(hypot(z.re / 2., z.im / 2.)) + LN_2 * 2.,
            atan2(z.im, z.re),
        )
    } else {
        let (s1, _) = c_sqrt(c(z.re - 1., z.im));
        let (s2, _) = c_sqrt(c(z.re + 1., z.im));
        c(
            asinh(fused(s1.re, s2.re, s1.im * s2.im)),
            2. * atan2(s1.im, s2.re),
        )
    };
    (r, Errno::Clear)
}

fn c_asin(z: C) -> (C, Errno) {
    let (s, errno) = c_asinh(c(-z.im, z.re));
    (c(s.im, -s.re), errno)
}

fn c_asinh(z: C) -> (C, Errno) {
    if let Some(result) = special(z, &ASINH_SPECIAL) {
        return result;
    }
    let r = if z.re.abs() > CM_LARGE_DOUBLE || z.im.abs() > CM_LARGE_DOUBLE {
        let magnitude = log(hypot(z.re / 2., z.im / 2.)) + LN_2 * 2.;
        let re = if z.im >= 0. {
            magnitude.copysign(z.re)
        } else {
            -magnitude.copysign(-z.re)
        };
        c(re, atan2(z.im, z.re.abs()))
    } else {
        let (s1, _) = c_sqrt(c(1. + z.im, -z.re));
        let (s2, _) = c_sqrt(c(1. - z.im, z.re));
        c(
            asinh(fused(s1.re, s2.im, -(s2.re * s1.im))),
            atan2(z.im, fused(s1.re, s2.re, -(s1.im * s2.im))),
        )
    };
    (r, Errno::Clear)
}

fn c_atan(z: C) -> (C, Errno) {
    let (s, errno) = c_atanh(c(-z.im, z.re));
    (c(s.im, -s.re), errno)
}

fn c_atanh(z: C) -> (C, Errno) {
    if let Some(result) = special(z, &ATANH_SPECIAL) {
        return result;
    }
    if z.re < 0. {
        let (r, errno) = c_atanh(neg(z));
        return (neg(r), errno);
    }
    let ay = z.im.abs();
    if z.re > cm_sqrt_large_double() || ay > cm_sqrt_large_double() {
        let h = hypot(z.re / 2., z.im / 2.);
        (c(z.re / 4. / h / h, (PI / 2.).copysign(z.im)), Errno::Clear)
    } else if z.re == 1. && ay < cm_sqrt_dbl_min() {
        if ay == 0. {
            (c(INF, z.im), Errno::Domain)
        } else {
            (
                c(
                    -log(sqrt(ay) / sqrt(hypot(ay, 2.))),
                    (atan2(2., -ay) / 2.).copysign(z.im),
                ),
                Errno::Clear,
            )
        }
    } else {
        let re = m_log1p(4. * z.re / fused(1. - z.re, 1. - z.re, ay * ay)) / 4.;
        let im = -atan2(-2. * z.im, fused(1. - z.re, 1. + z.re, -(ay * ay))) / 2.;
        (c(re, im), Errno::Clear)
    }
}

fn c_cos(z: C) -> (C, Errno) {
    c_cosh(c(-z.im, z.re))
}

fn c_cosh(z: C) -> (C, Errno) {
    if !z.re.is_finite() || !z.im.is_finite() {
        let r = if z.re.is_infinite() && z.im.is_finite() && z.im != 0. {
            if z.re > 0. {
                c(INF.copysign(cos(z.im)), INF.copysign(sin(z.im)))
            } else {
                c(INF.copysign(cos(z.im)), -INF.copysign(sin(z.im)))
            }
        } else {
            COSH_SPECIAL[special_type(z.re)][special_type(z.im)]
        };
        let errno = if z.im.is_infinite() && !z.re.is_nan() {
            Errno::Domain
        } else {
            Errno::Clear
        };
        return (r, errno);
    }
    let r = if z.re.abs() > cm_log_large_double() {
        let x_minus_one = z.re - 1f64.copysign(z.re);
        c(
            cos(z.im) * cosh(x_minus_one) * E,
            sin(z.im) * sinh(x_minus_one) * E,
        )
    } else {
        c(cos(z.im) * cosh(z.re), sin(z.im) * sinh(z.re))
    };
    (r, overflow(r))
}

/// `ERANGE` when either part overflowed, else a clear `errno`.
const fn overflow(r: C) -> Errno {
    if r.re.is_infinite() || r.im.is_infinite() {
        Errno::Range
    } else {
        Errno::Clear
    }
}

fn c_exp(z: C) -> (C, Errno) {
    if !z.re.is_finite() || !z.im.is_finite() {
        let r = if z.re.is_infinite() && z.im.is_finite() && z.im != 0. {
            if z.re > 0. {
                c(INF.copysign(cos(z.im)), INF.copysign(sin(z.im)))
            } else {
                c(0f64.copysign(cos(z.im)), 0f64.copysign(sin(z.im)))
            }
        } else {
            EXP_SPECIAL[special_type(z.re)][special_type(z.im)]
        };
        let errno = if z.im.is_infinite() && (z.re.is_finite() || (z.re.is_infinite() && z.re > 0.))
        {
            Errno::Domain
        } else {
            Errno::Clear
        };
        return (r, errno);
    }
    let r = if z.re > cm_log_large_double() {
        let l = exp(z.re - 1.);
        c(l * cos(z.im) * E, l * sin(z.im) * E)
    } else {
        let l = exp(z.re);
        c(l * cos(z.im), l * sin(z.im))
    };
    (r, overflow(r))
}

fn c_log(z: C) -> (C, Errno) {
    if let Some(result) = special(z, &LOG_SPECIAL) {
        return result;
    }
    let ax = z.re.abs();
    let ay = z.im.abs();
    let re = if ax > CM_LARGE_DOUBLE || ay > CM_LARGE_DOUBLE {
        log(hypot(ax / 2., ay / 2.)) + LN_2
    } else if ax < DBL_MIN && ay < DBL_MIN {
        if ax > 0. || ay > 0. {
            log(hypot(ldexp(ax, DBL_MANT_DIG), ldexp(ay, DBL_MANT_DIG)))
                - f64::from(DBL_MANT_DIG) * LN_2
        } else {
            return (c(-INF, atan2(z.im, z.re)), Errno::Domain);
        }
    } else {
        let h = hypot(ax, ay);
        if (0.71..=1.73).contains(&h) {
            let (am, an) = if ax > ay { (ax, ay) } else { (ay, ax) };
            m_log1p(fused(am - 1., am + 1., an * an)) / 2.
        } else {
            log(h)
        }
    };
    (c(re, atan2(z.im, z.re)), Errno::Clear)
}

fn c_log10(z: C) -> (C, Errno) {
    let (r, errno) = c_log(z);
    (c(r.re / LN_10, r.im / LN_10), errno)
}

fn c_sin(z: C) -> (C, Errno) {
    let (s, errno) = c_sinh(c(-z.im, z.re));
    (c(s.im, -s.re), errno)
}

fn c_sinh(z: C) -> (C, Errno) {
    if !z.re.is_finite() || !z.im.is_finite() {
        let r = if z.re.is_infinite() && z.im.is_finite() && z.im != 0. {
            if z.re > 0. {
                c(INF.copysign(cos(z.im)), INF.copysign(sin(z.im)))
            } else {
                c(-INF.copysign(cos(z.im)), INF.copysign(sin(z.im)))
            }
        } else {
            SINH_SPECIAL[special_type(z.re)][special_type(z.im)]
        };
        let errno = if z.im.is_infinite() && !z.re.is_nan() {
            Errno::Domain
        } else {
            Errno::Clear
        };
        return (r, errno);
    }
    let r = if z.re.abs() > cm_log_large_double() {
        let x_minus_one = z.re - 1f64.copysign(z.re);
        c(
            cos(z.im) * sinh(x_minus_one) * E,
            sin(z.im) * cosh(x_minus_one) * E,
        )
    } else {
        c(cos(z.im) * sinh(z.re), sin(z.im) * cosh(z.re))
    };
    (r, overflow(r))
}

fn c_sqrt(z: C) -> (C, Errno) {
    if let Some(result) = special(z, &SQRT_SPECIAL) {
        return result;
    }
    if z.re == 0. && z.im == 0. {
        return (c(0., z.im), Errno::Clear);
    }
    let mut ax = z.re.abs();
    let ay = z.im.abs();
    let s = if ax < DBL_MIN && ay < DBL_MIN {
        ax = ldexp(ax, CM_SCALE_UP);
        ldexp(sqrt(ax + hypot(ax, ldexp(ay, CM_SCALE_UP))), CM_SCALE_DOWN)
    } else {
        ax /= 8.;
        2. * sqrt(ax + hypot(ax, ay / 8.))
    };
    let d = ay / (2. * s);
    let r = if z.re >= 0. {
        c(s, d.copysign(z.im))
    } else {
        c(d, s.copysign(z.im))
    };
    (r, Errno::Clear)
}

fn c_tan(z: C) -> (C, Errno) {
    let (s, errno) = c_tanh(c(-z.im, z.re));
    (c(s.im, -s.re), errno)
}

fn c_tanh(z: C) -> (C, Errno) {
    if !z.re.is_finite() || !z.im.is_finite() {
        let r = if z.re.is_infinite() && z.im.is_finite() && z.im != 0. {
            let sign = 0f64.copysign(2. * sin(z.im) * cos(z.im));
            if z.re > 0. {
                c(1.0, sign)
            } else {
                c(-1.0, sign)
            }
        } else {
            TANH_SPECIAL[special_type(z.re)][special_type(z.im)]
        };
        let errno = if z.im.is_infinite() && z.re.is_finite() {
            Errno::Domain
        } else {
            Errno::Clear
        };
        return (r, errno);
    }
    let r = if z.re.abs() > cm_log_large_double() {
        c(
            1f64.copysign(z.re),
            4. * sin(z.im) * cos(z.im) * exp(-2. * z.re.abs()),
        )
    } else {
        let tx = tanh(z.re);
        let ty = tan(z.im);
        let cx = 1. / cosh(z.re);
        let txty = tx * ty;
        let denom = fused(txty, txty, 1.);
        c(tx * fused(ty, ty, 1.) / denom, ((ty / denom) * cx) * cx)
    };
    (r, Errno::Clear)
}

/// A numerator of `_Py_c_quot`, `a * b + c` with `c` the term outside the product. When both
/// `c` and the product are NaN the result is `c`'s NaN, sign included, as on both oracles: arm64
/// fuses the expression and FMA propagates the addend's NaN first, and on x86-64 clang
/// vectorises the two numerators as `addpd` with the addends as the first operand.
#[inline]
fn numerator(a: f64, b: f64, c: f64) -> f64 {
    if c.is_nan() { c } else { fused(a, b, c) }
}

/// `_Py_c_quot`, with its `EDOM` on division by zero.
fn c_quot(a: C, b: C) -> (C, Errno) {
    let abs_breal = b.re.abs();
    let abs_bimag = b.im.abs();
    let mut errno = Errno::Clear;
    let mut r = if abs_breal >= abs_bimag {
        if abs_breal == 0.0 {
            errno = Errno::Domain;
            c(0., 0.)
        } else {
            let ratio = b.im / b.re;
            let denom = fused(b.im, ratio, b.re);
            c(
                numerator(a.im, ratio, a.re) / denom,
                numerator(-a.re, ratio, a.im) / denom,
            )
        }
    } else if abs_bimag >= abs_breal {
        let ratio = b.re / b.im;
        let denom = fused(b.re, ratio, b.im);
        c(
            numerator(a.re, ratio, a.im) / denom,
            numerator(a.im, ratio, -a.re) / denom,
        )
    } else {
        c(N, N)
    };
    if r.re.is_nan() && r.im.is_nan() {
        if (a.re.is_infinite() || a.im.is_infinite()) && b.re.is_finite() && b.im.is_finite() {
            let x = (if a.re.is_infinite() { 1.0_f64 } else { 0.0 }).copysign(a.re);
            let y = (if a.im.is_infinite() { 1.0_f64 } else { 0.0 }).copysign(a.im);
            r = c(
                INF * fused(x, b.re, y * b.im),
                INF * fused(y, b.re, -(x * b.im)),
            );
        } else if (abs_breal.is_infinite() || abs_bimag.is_infinite())
            && a.re.is_finite()
            && a.im.is_finite()
        {
            let x = (if b.re.is_infinite() { 1.0_f64 } else { 0.0 }).copysign(b.re);
            let y = (if b.im.is_infinite() { 1.0_f64 } else { 0.0 }).copysign(b.im);
            r = c(
                0.0 * fused(a.re, x, a.im * y),
                0.0 * fused(a.im, x, -(a.re * y)),
            );
        }
    }
    (r, errno)
}

/// `_Py_c_abs`, with its `ERANGE` on overflow.
fn c_abs(z: C) -> (f64, Errno) {
    if !z.re.is_finite() || !z.im.is_finite() {
        if z.re.is_infinite() {
            return (z.re.abs(), Errno::Clear);
        }
        if z.im.is_infinite() {
            return (z.im.abs(), Errno::Clear);
        }
        return (N, Errno::Clear);
    }
    let result = hypot(z.re, z.im);
    let errno = if result.is_finite() {
        Errno::Clear
    } else {
        Errno::Range
    };
    (result, errno)
}

/// `math_error`.
fn math_error(rt: &mut Rt, errno: Errno) -> objects::Raised {
    match errno {
        Errno::Range => rt.raise(Exc::OverflowError, "math range error"),
        Errno::Domain | Errno::Clear => rt.raise(Exc::ValueError, "math domain error"),
    }
}

fn argument(rt: &mut Rt, value: Value) -> PyResult<C> {
    let (re, im) = complex::as_c_complex(rt, value)?;
    Ok(c(re, im))
}

fn complex_result(rt: &mut Rt, (r, errno): (C, Errno)) -> PyResult<Value> {
    if errno == Errno::Clear {
        complex::new(rt, r.re, r.im)
    } else {
        Err(math_error(rt, errno))
    }
}

macro_rules! complex_functions {
    ($(($name:ident, $kernel:ident)),+ $(,)?) => {
        $(fn $name(rt: &mut Rt, _: Value, z: Value) -> PyResult<Value> {
            let z = argument(rt, z)?;
            complex_result(rt, $kernel(z))
        })+
    };
}

complex_functions! {
    (acos_fn, c_acos),
    (acosh_fn, c_acosh),
    (asin_fn, c_asin),
    (asinh_fn, c_asinh),
    (atan_fn, c_atan),
    (atanh_fn, c_atanh),
    (cos_fn, c_cos),
    (cosh_fn, c_cosh),
    (exp_fn, c_exp),
    (log10_fn, c_log10),
    (sin_fn, c_sin),
    (sinh_fn, c_sinh),
    (sqrt_fn, c_sqrt),
    (tan_fn, c_tan),
    (tanh_fn, c_tanh),
}

fn log_fn(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let x = argument(rt, args[0])?;
    let (mut r, mut errno) = c_log(x);
    if let Some(&base) = args.get(1) {
        let y = argument(rt, base)?;
        // The base's logarithm sets errno afresh; the division can only add EDOM.
        let (y, base_errno) = c_log(y);
        let (quotient, quotient_errno) = c_quot(r, y);
        r = quotient;
        errno = if quotient_errno == Errno::Clear {
            base_errno
        } else {
            quotient_errno
        };
    }
    complex_result(rt, (r, errno))
}

/// The calling thread's `errno` slot.
#[cfg(target_vendor = "apple")]
fn errno_location() -> *mut libc::c_int {
    // SAFETY: `__error` has no preconditions.
    unsafe { libc::__error() }
}

/// The calling thread's `errno` slot.
#[cfg(not(target_vendor = "apple"))]
fn errno_location() -> *mut libc::c_int {
    // SAFETY: `__errno_location` has no preconditions.
    unsafe { libc::__errno_location() }
}

fn phase_fn(rt: &mut Rt, _: Value, z: Value) -> PyResult<Value> {
    let z = argument(rt, z)?;
    // CPython clears `errno` around `atan2` and raises whatever the C library left there:
    // glibc reports an angle that underflows as `ERANGE`, Apple's libm never sets it.
    let errno = errno_location();
    // SAFETY: the calling thread's own `errno`, written and read on this thread only.
    unsafe { errno.write(0) };
    let phi = atan2(z.im, z.re);
    // SAFETY: as above.
    match unsafe { errno.read() } {
        0 => Ok(Value::from_f64(phi)),
        libc::EDOM => Err(math_error(rt, Errno::Domain)),
        libc::ERANGE => Err(math_error(rt, Errno::Range)),
        // `math_error`'s fallback: `PyErr_SetFromErrno(PyExc_ValueError)`.
        other => {
            // SAFETY: `strerror` accepts every integer and returns a C string.
            let text = unsafe { core::ffi::CStr::from_ptr(libc::strerror(other)) }
                .to_string_lossy()
                .into_owned();
            let text = string::from_str(rt, &text)?;
            let number = Value::int(i64::from(other)).expect("an errno is a small int");
            let args = tuple::from_slice(rt, &[number, text])?;
            Err(rt.raise(Exc::ValueError, objects::ErrArg::Args(args)))
        }
    }
}

fn polar_fn(rt: &mut Rt, _: Value, z: Value) -> PyResult<Value> {
    let z = argument(rt, z)?;
    let phi = atan2(z.im, z.re);
    let (r, errno) = c_abs(z);
    if errno != Errno::Clear {
        return Err(math_error(rt, errno));
    }
    tuple::from_slice(rt, &[Value::from_f64(r), Value::from_f64(phi)])
}

fn rect_fn(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let r = number::as_f64(rt, args[0])?;
    let phi = number::as_f64(rt, args[1])?;
    let (z, errno) = if !r.is_finite() || !phi.is_finite() {
        let z = if r.is_infinite() && phi.is_finite() && phi != 0. {
            if r > 0. {
                c(INF.copysign(cos(phi)), INF.copysign(sin(phi)))
            } else {
                c(-INF.copysign(cos(phi)), -INF.copysign(sin(phi)))
            }
        } else {
            RECT_SPECIAL[special_type(r)][special_type(phi)]
        };
        let errno = if r != 0. && !r.is_nan() && phi.is_infinite() {
            Errno::Domain
        } else {
            Errno::Clear
        };
        (z, errno)
    } else if phi == 0.0 {
        (c(r, r * phi), Errno::Clear)
    } else {
        (c(r * cos(phi), r * sin(phi)), Errno::Clear)
    };
    complex_result(rt, (z, errno))
}

fn isfinite_fn(rt: &mut Rt, _: Value, z: Value) -> PyResult<Value> {
    let z = argument(rt, z)?;
    Ok(Value::from_bool(z.re.is_finite() && z.im.is_finite()))
}

fn isnan_fn(rt: &mut Rt, _: Value, z: Value) -> PyResult<Value> {
    let z = argument(rt, z)?;
    Ok(Value::from_bool(z.re.is_nan() || z.im.is_nan()))
}

fn isinf_fn(rt: &mut Rt, _: Value, z: Value) -> PyResult<Value> {
    let z = argument(rt, z)?;
    Ok(Value::from_bool(z.re.is_infinite() || z.im.is_infinite()))
}

/// Argument Clinic binding for `isclose(a, b, /?, *, rel_tol, abs_tol)`.
fn bind_isclose(rt: &mut Rt, args: &[Value], kwnames: Value) -> PyResult<[Value; 4]> {
    const NAMES: [&str; 4] = ["a", "b", "rel_tol", "abs_tol"];
    let keys = Gc::<tuple::Tuple>::downcast(kwnames);
    let keywords = keys.map_or(0, tuple::len);
    let positional = args.len() - keywords;
    if positional > 2 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("isclose() takes exactly 2 positional arguments ({positional} given)"),
        ));
    }
    let mut values = Value::padded::<4>(&args[..positional]);
    // The first bad keyword is reported only after the missing-argument check.
    let mut unexpected = None;
    for index in 0..keywords {
        let key = tuple::item(keys.expect("keyword names"), index);
        let text = Gc::<string::Str>::downcast(key).map_or_else(String::new, |key| key.to_string());
        match NAMES.iter().position(|name| *name == text) {
            Some(slot) if slot >= positional => values[slot] = args[positional + index],
            slot => {
                if unexpected.is_none() {
                    unexpected = Some((text, slot));
                }
            }
        }
    }
    for (slot, name) in NAMES.iter().enumerate().take(2) {
        if values[slot].is_missing() {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "isclose() missing required argument '{name}' (pos {})",
                    slot + 1
                ),
            ));
        }
    }
    match unexpected {
        None => Ok(values),
        Some((text, Some(slot))) => Err(rt.raise(
            Exc::TypeError,
            format!(
                "argument for isclose() given by name ('{text}') and position ({})",
                slot + 1
            ),
        )),
        Some((text, None)) => Err(rt.raise(
            Exc::TypeError,
            format!("isclose() got an unexpected keyword argument '{text}'"),
        )),
    }
}

fn isclose_fn(rt: &mut Rt, _: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [a, b, rel_tol, abs_tol] = bind_isclose(rt, args, kwnames)?;
    let a = argument(rt, a)?;
    let b = argument(rt, b)?;
    let rel_tol = if rel_tol.is_missing() {
        1e-09
    } else {
        number::as_f64(rt, rel_tol)?
    };
    let abs_tol = if abs_tol.is_missing() {
        0.0
    } else {
        number::as_f64(rt, abs_tol)?
    };
    if rel_tol < 0.0 || abs_tol < 0.0 {
        return Err(rt.raise(Exc::ValueError, "tolerances must be non-negative"));
    }
    if a.re == b.re && a.im == b.im {
        return Ok(Value::TRUE);
    }
    if a.re.is_infinite() || a.im.is_infinite() || b.re.is_infinite() || b.im.is_infinite() {
        return Ok(Value::FALSE);
    }
    let (diff, _) = c_abs(c(a.re - b.re, a.im - b.im));
    let close = diff <= rel_tol * c_abs(b).0 || diff <= rel_tol * c_abs(a).0 || diff <= abs_tol;
    Ok(Value::from_bool(close))
}

const fn one_or_two(f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> NativeFn {
    NativeFn::Positional { min: 1, max: 2, f }
}

const fn two(f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> NativeFn {
    NativeFn::Positional { min: 2, max: 2, f }
}

macro_rules! unary_defs {
    ($(($name:literal, $f:ident)),+ $(,)?) => {
        [$(MethodDef::method($name, NativeFn::OneArg($f)),)+]
    };
}

static UNARY: [MethodDef; 19] = unary_defs![
    ("acos", acos_fn),
    ("acosh", acosh_fn),
    ("asin", asin_fn),
    ("asinh", asinh_fn),
    ("atan", atan_fn),
    ("atanh", atanh_fn),
    ("cos", cos_fn),
    ("cosh", cosh_fn),
    ("exp", exp_fn),
    ("isfinite", isfinite_fn),
    ("isinf", isinf_fn),
    ("isnan", isnan_fn),
    ("log10", log10_fn),
    ("phase", phase_fn),
    ("polar", polar_fn),
    ("sin", sin_fn),
    ("sinh", sinh_fn),
    ("sqrt", sqrt_fn),
    ("tan", tan_fn),
];

static OTHER: [MethodDef; 4] = [
    MethodDef::method("tanh", NativeFn::OneArg(tanh_fn)),
    MethodDef::method("isclose", NativeFn::Keywords(isclose_fn)),
    MethodDef::method("log", one_or_two(log_fn)),
    MethodDef::method("rect", two(rect_fn)),
];

/// Creates `cmath` with its functions and constants.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "cmath")?;
    let doc = string::from_str(
        &mut vm.rt,
        "This module provides access to mathematical functions for complex\nnumbers.",
    )?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for definition in UNARY.iter().chain(&OTHER) {
        crate::module::native(&mut vm.rt, module, definition)?;
    }
    for (name, value) in [("pi", PI), ("e", E), ("tau", TAU), ("inf", INF), ("nan", N)] {
        crate::module::add(vm, module, name, Value::from_f64(value))?;
    }
    let infj = complex::new(&mut vm.rt, 0.0, INF)?;
    crate::module::add(vm, module, "infj", infj)?;
    let nanj = complex::new(&mut vm.rt, 0.0, N)?;
    crate::module::add(vm, module, "nanj", nanj)?;
    Ok(module)
}
