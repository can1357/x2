//! Numeric predicates shared by Python's `math` module and JavaScript's globals.

/// Whether `x` is finite.
#[crate::binding::native(py = "isfinite", js = "isFinite")]
pub fn is_finite(x: f64) -> bool {
    x.is_finite()
}

/// Whether `x` is NaN.
#[crate::binding::native(py = "isnan", js = "isNaN")]
pub fn is_nan(x: f64) -> bool {
    x.is_nan()
}
