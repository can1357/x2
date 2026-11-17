//! The native `_statistics` accelerator: `_normal_dist_inv_cdf` (Wichura's AS241).
//!
//! `CPython` builds this with clang's `-ffp-contract=on`, so every Horner step
//! `acc * r + c`, the `0.180625 - q * q` term and the final `mu + x * sigma` are single
//! fused multiply-adds; [`f64::mul_add`] reproduces them bit for bit. `log` is the
//! platform C function, as in `CPython`.

use abi::Value;
use objects::{Exc, MethodDef, NativeFn, PyResult, Rt, number, string};
use vm::VmThread;

fn log(x: f64) -> f64 {
    // SAFETY: the platform C `log` takes and returns a plain double, accepts every binary64
    // input and touches no memory.
    unsafe { super::math::libm::log(x) }
}

const CENTRAL_NUM: [f64; 8] = [
    2509.0809287301227,
    33430.57558358813,
    67265.7709270087,
    45921.95393154987,
    13731.69376550946,
    1971.5909503065513,
    133.14166789178438,
    3.3871328727963665,
];
const CENTRAL_DEN: [f64; 8] = [
    5226.495278852854,
    28729.085735721943,
    39307.89580009271,
    21213.794301586597,
    5394.196021424751,
    687.1870074920579,
    42.31333070160091,
    1.0,
];
const NEAR_NUM: [f64; 8] = [
    0.0007745450142783414,
    0.022723844989269184,
    0.2417807251774506,
    1.2704582524523684,
    3.6478483247632045,
    5.769497221460691,
    4.630337846156546,
    1.4234371107496835,
];
const NEAR_DEN: [f64; 8] = [
    1.0507500716444169e-09,
    0.0005475938084995345,
    0.015198666563616457,
    0.14810397642748008,
    0.6897673349851,
    1.6763848301838038,
    2.053191626637759,
    1.0,
];
const TAIL_NUM: [f64; 8] = [
    2.0103343992922881e-07,
    2.7115555687434876e-05,
    0.0012426609473880784,
    0.026532189526576124,
    0.29656057182850487,
    1.7848265399172913,
    5.463784911164114,
    6.657904643501103,
];
const TAIL_DEN: [f64; 8] = [
    2.0442631033899397e-15,
    1.421511758316446e-07,
    1.8463183175100548e-05,
    0.0007868691311456133,
    0.014875361290850615,
    0.1369298809227358,
    0.599832206555888,
    1.0,
];

/// `((((c0 * r + c1) * r + c2) ...) * r + c7)`, each step one fused multiply-add.
fn horner(coefficients: &[f64; 8], r: f64) -> f64 {
    coefficients[1..]
        .iter()
        .fold(coefficients[0], |accumulator, &c| accumulator.mul_add(r, c))
}

/// `_statistics__normal_dist_inv_cdf_impl`; `None` where `CPython` raises.
fn inv_cdf(p: f64, mu: f64, sigma: f64) -> Option<f64> {
    if p <= 0.0 || p >= 1.0 {
        return None;
    }
    let q = p - 0.5;
    if q.abs() <= 0.425 {
        let r = (-q).mul_add(q, 0.180_625);
        let num = horner(&CENTRAL_NUM, r) * q;
        let den = horner(&CENTRAL_DEN, r);
        if den == 0.0 {
            return None;
        }
        return Some((num / den).mul_add(sigma, mu));
    }
    let r = if q <= 0.0 { p } else { 1.0 - p };
    if r <= 0.0 || r >= 1.0 {
        return None;
    }
    let r = (-log(r)).sqrt();
    let (num, den) = if r <= 5.0 {
        let r = r - 1.6;
        (horner(&NEAR_NUM, r), horner(&NEAR_DEN, r))
    } else {
        let r = r - 5.0;
        (horner(&TAIL_NUM, r), horner(&TAIL_DEN, r))
    };
    if den == 0.0 {
        return None;
    }
    let x = num / den;
    let x = if q < 0.0 { -x } else { x };
    Some(x.mul_add(sigma, mu))
}

fn normal_dist_inv_cdf(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let p = number::as_f64(rt, args[0])?;
    let mu = number::as_f64(rt, args[1])?;
    let sigma = number::as_f64(rt, args[2])?;
    match inv_cdf(p, mu, sigma) {
        Some(x) => Ok(Value::from_f64(x)),
        None => Err(rt.raise(Exc::ValueError, "inv_cdf undefined for these parameters")),
    }
}

static INV_CDF: MethodDef = MethodDef::method(
    "_normal_dist_inv_cdf",
    NativeFn::Positional {
        min: 3,
        max: 3,
        f: normal_dist_inv_cdf,
    },
)
.with_doc("_normal_dist_inv_cdf($module, p, mu, sigma, /)\n--\n\n");

/// Creates `_statistics`, the accelerator `statistics.NormalDist.inv_cdf` imports.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "_statistics")?;
    let doc = string::from_str(&mut vm.rt, "Accelerators for the statistics module.\n")?;
    crate::module::add(vm, module, "__doc__", doc)?;
    crate::module::native(&mut vm.rt, module, &INV_CDF)?;
    Ok(module)
}
