//! `PyComplex_*`, the `Py_complex` arithmetic (`_Py_c_*`) and the `Complex` mirror kind.
//!
//! A complex mirror is a real `PyComplexObject` whose `cval` holds the value; complex
//! subclass instances (numpy's `complex128` included) get one sized by their C type, and a
//! C-primary instance becomes an x2 complex-subclass instance at its first crossing. The
//! arithmetic functions port `Objects/complexobject.c` exactly, including `errno`.

use abi::Value;
use objects::{Exc, PyResult, Rt, complex};

use crate::ffi::{Py_complex, PyComplexObject, PyObject};
use crate::long::{errno, kind_size, set_errno};
use crate::mirror::{self, KindOps, MirrorKind};

// -------------------------------------------------------------------------------------------
// The Complex mirror kind.

fn complex_size(rt: &Rt, value: Value) -> usize {
    kind_size(rt, value, size_of::<PyComplexObject>())
}

unsafe fn complex_init(rt: &mut Rt, op: *mut PyObject, value: Value) -> PyResult<()> {
    let Some((real, imag)) = complex::parts(rt, value) else {
        return Err(rt.raise(Exc::SystemError, "a complex mirror of a non-complex value"));
    };
    // SAFETY: a Complex mirror is at least a `PyComplexObject`.
    unsafe { (*op.cast::<PyComplexObject>()).cval = Py_complex { real, imag } };
    Ok(())
}

/// The x2 value of a C-primary complex subtype instance: its type with the stored `cval`.
unsafe fn complex_bind(rt: &mut Rt, op: *mut PyObject) -> PyResult<Value> {
    // SAFETY: a Complex object is at least a `PyComplexObject`; its type pointer is valid.
    let (real, imag, ty) = unsafe {
        let cval = &(*op.cast::<PyComplexObject>()).cval;
        (cval.real, cval.imag, mirror::type_of_c((*op).ob_type))
    };
    match ty {
        Some(ty) => complex::new_subclass(rt, ty, real, imag),
        None => Err(rt.raise(Exc::SystemError, "the type of a C object is not ready")),
    }
}

static COMPLEX_OPS: KindOps = KindOps {
    size: complex_size,
    init: complex_init,
    bind: Some(complex_bind),
    refresh: None,
    clear: None,
    live_size: None,
    set_live_size: None,
};

/// Registers the `Complex` kind.
pub(crate) fn init() {
    // SAFETY: called once from `crate::init` on the interpreter thread.
    unsafe { mirror::register_kind(MirrorKind::Complex, &COMPLEX_OPS) };
}

// -------------------------------------------------------------------------------------------
// Objects.

/// `PyComplex_FromDoubles`: new complex.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyComplex_FromDoubles(real: f64, imag: f64) -> *mut PyObject {
    // SAFETY: exported-function contract (interpreter thread, after init).
    let rt = unsafe { crate::rt() };
    let result = complex::new(rt, real, imag);
    // SAFETY: as above.
    unsafe { mirror::ret(rt, result) }
}

/// `PyComplex_FromCComplex`: new complex.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyComplex_FromCComplex(value: Py_complex) -> *mut PyObject {
    // SAFETY: forwarded.
    unsafe { PyComplex_FromDoubles(value.real, value.imag) }
}

/// The components of `op` as `PyComplex_AsCComplex` reads them (complex storage, then
/// `__complex__`, then `PyFloat_AsDouble`).
///
/// # Safety
/// Exported-function contract; `op` null or valid.
unsafe fn components(op: *mut PyObject) -> Option<(f64, f64)> {
    // SAFETY: forwarded.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object.
    unsafe { mirror::value(rt, op) }
        .and_then(|v| complex::as_c_complex(rt, v))
        .ok()
}

/// `PyComplex_AsCComplex`: the value; `{-1.0, 0.0}` with an exception on failure.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyComplex_AsCComplex(op: *mut PyObject) -> Py_complex {
    // SAFETY: forwarded.
    let (real, imag) = unsafe { components(op) }.unwrap_or((-1.0, 0.0));
    Py_complex { real, imag }
}

/// `PyComplex_RealAsDouble`: the real part; -1.0 with an exception on failure.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyComplex_RealAsDouble(op: *mut PyObject) -> f64 {
    // SAFETY: forwarded.
    unsafe { components(op) }.map_or(-1.0, |(real, _)| real)
}

/// `PyComplex_ImagAsDouble`: the imaginary part (0.0 for real numbers); -1.0 on failure.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyComplex_ImagAsDouble(op: *mut PyObject) -> f64 {
    // SAFETY: forwarded.
    unsafe { components(op) }.map_or(-1.0, |(_, imag)| imag)
}

// -------------------------------------------------------------------------------------------
// Arithmetic.

const fn c(real: f64, imag: f64) -> Py_complex {
    Py_complex { real, imag }
}

/// `_Py_c_sum`: `a + b`.
#[unsafe(no_mangle)]
pub extern "C" fn _Py_c_sum(a: Py_complex, b: Py_complex) -> Py_complex {
    c(a.real + b.real, a.imag + b.imag)
}

/// `_Py_c_diff`: `a - b`.
#[unsafe(no_mangle)]
pub extern "C" fn _Py_c_diff(a: Py_complex, b: Py_complex) -> Py_complex {
    c(a.real - b.real, a.imag - b.imag)
}

/// `_Py_c_neg`: `-a`.
#[unsafe(no_mangle)]
pub extern "C" fn _Py_c_neg(a: Py_complex) -> Py_complex {
    c(-a.real, -a.imag)
}

/// `copysign(1.0 if inf else 0.0, x)`.
const fn boxed(x: f64) -> f64 {
    let unit: f64 = if x.is_infinite() { 1.0 } else { 0.0 };
    unit.copysign(x)
}

/// A NaN replaced by a zero of its sign.
const fn denan(x: f64) -> f64 {
    if x.is_nan() { 0.0_f64.copysign(x) } else { x }
}

/// The product with C11 Annex G infinity recovery.
fn product(z: (f64, f64), w: (f64, f64)) -> (f64, f64) {
    let (mut a, mut b) = z;
    let (mut cc, mut d) = w;
    let (ac, bd, ad, bc) = (a * cc, b * d, a * d, b * cc);
    let mut r = (ac - bd, ad + bc);
    if r.0.is_nan() && r.1.is_nan() {
        let z_infinite = a.is_infinite() || b.is_infinite();
        if z_infinite {
            a = boxed(a);
            b = boxed(b);
            cc = denan(cc);
            d = denan(d);
        }
        let w_infinite = cc.is_infinite() || d.is_infinite();
        if w_infinite {
            cc = boxed(cc);
            d = boxed(d);
            a = denan(a);
            b = denan(b);
        }
        let overflowed = !z_infinite
            && !w_infinite
            && (ac.is_infinite() || bd.is_infinite() || ad.is_infinite() || bc.is_infinite());
        if overflowed {
            a = denan(a);
            b = denan(b);
            cc = denan(cc);
            d = denan(d);
        }
        if z_infinite || w_infinite || overflowed {
            r = (
                f64::INFINITY * (a * cc - b * d),
                f64::INFINITY * (a * d + b * cc),
            );
        }
    }
    r
}

/// `_Py_c_prod`: `a * b`.
#[unsafe(no_mangle)]
pub extern "C" fn _Py_c_prod(a: Py_complex, b: Py_complex) -> Py_complex {
    let (real, imag) = product((a.real, a.imag), (b.real, b.imag));
    c(real, imag)
}

/// The quotient (Smith's algorithm with Annex G recovery); `EDOM` on division by zero.
fn quotient(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    let abs_breal = b.0.abs();
    let abs_bimag = b.1.abs();
    let mut r = if abs_breal >= abs_bimag {
        if abs_breal == 0.0 {
            set_errno(libc::EDOM);
            (0.0, 0.0)
        } else {
            let ratio = b.1 / b.0;
            let denom = b.0 + b.1 * ratio;
            ((a.0 + a.1 * ratio) / denom, (a.1 - a.0 * ratio) / denom)
        }
    } else if abs_bimag >= abs_breal {
        let ratio = b.0 / b.1;
        let denom = b.0 * ratio + b.1;
        ((a.0 * ratio + a.1) / denom, (a.1 * ratio - a.0) / denom)
    } else {
        (f64::NAN, f64::NAN)
    };
    if r.0.is_nan() && r.1.is_nan() {
        if (a.0.is_infinite() || a.1.is_infinite()) && b.0.is_finite() && b.1.is_finite() {
            let x = boxed(a.0);
            let y = boxed(a.1);
            r = (
                f64::INFINITY * (x * b.0 + y * b.1),
                f64::INFINITY * (y * b.0 - x * b.1),
            );
        } else if (abs_breal.is_infinite() || abs_bimag.is_infinite())
            && a.0.is_finite()
            && a.1.is_finite()
        {
            let x = boxed(b.0);
            let y = boxed(b.1);
            r = (0.0 * (a.0 * x + a.1 * y), 0.0 * (a.1 * x - a.0 * y));
        }
    }
    r
}

/// `_Py_c_quot`: `a / b`; `errno = EDOM` and 0 for a zero divisor.
#[unsafe(no_mangle)]
pub extern "C" fn _Py_c_quot(a: Py_complex, b: Py_complex) -> Py_complex {
    let (real, imag) = quotient((a.real, a.imag), (b.real, b.imag));
    c(real, imag)
}

/// `_Py_c_pow`: `a ** b`; `errno = EDOM` for zero to a negative or complex power, `ERANGE` on
/// overflow (`_Py_ADJUST_ERANGE2`).
#[unsafe(no_mangle)]
pub extern "C" fn _Py_c_pow(a: Py_complex, b: Py_complex) -> Py_complex {
    if b.real == 0.0 && b.imag == 0.0 {
        return c(1.0, 0.0);
    }
    if a.real == 0.0 && a.imag == 0.0 {
        if b.imag != 0.0 || b.real < 0.0 {
            set_errno(libc::EDOM);
        }
        return c(0.0, 0.0);
    }
    let vabs = a.real.hypot(a.imag);
    let mut len = vabs.powf(b.real);
    let at = a.imag.atan2(a.real);
    let mut phase = at * b.real;
    if b.imag != 0.0 {
        len *= (-at * b.imag).exp();
        phase += b.imag * vabs.ln();
    }
    let real = len * phase.cos();
    let imag = len * phase.sin();
    if real.is_infinite() || imag.is_infinite() {
        if errno() == 0 {
            set_errno(libc::ERANGE);
        }
    } else if errno() == libc::ERANGE {
        set_errno(0);
    }
    c(real, imag)
}

/// `_Py_c_abs`: `abs(z)`; `errno = ERANGE` on overflow, otherwise 0.
#[unsafe(no_mangle)]
pub extern "C" fn _Py_c_abs(z: Py_complex) -> f64 {
    if !z.real.is_finite() || !z.imag.is_finite() {
        if z.real.is_infinite() {
            set_errno(0);
            return z.real.abs();
        }
        if z.imag.is_infinite() {
            set_errno(0);
            return z.imag.abs();
        }
        return f64::NAN;
    }
    let result = z.real.hypot(z.imag);
    set_errno(if result.is_finite() { 0 } else { libc::ERANGE });
    result
}
