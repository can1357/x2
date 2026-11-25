//! Script access to host counters and the two-run instruction-cost measurement.

use abi::rooted;
use objects::int;
use vm::binding::{Fault, IntoReturn, Language, MethodDef, Object, PyResult, Rt, Value, native};

/// Python counter natives.
pub(super) const PY: &[MethodDef] = &[instructions::PY, cycles::PY, counters::PY, measure::PY];
/// JavaScript counter natives.
pub(super) const JS: &[MethodDef] = &[instructions::JS, cycles::JS, counters::JS, measure::JS];

/// Returns retired instructions, or None when the counter is unavailable.
#[native]
fn instructions() -> Option<u64> {
    pal::counters::instructions()
}

/// Returns CPU cycles, or None when the counter is unavailable.
#[native]
fn cycles() -> Option<u64> {
    pal::counters::cycles()
}

struct Report(pal::counters::Snapshot);

impl<L: Language> IntoReturn<L> for Report {
    fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
        let report = Object::<L>::new(rt)?;
        report.set(rt, "instructions", self.0.instructions)?;
        report.set(rt, "cycles", self.0.cycles)?;
        report.set(rt, "user_ns", self.0.user_ns)?;
        report.set(rt, "system_ns", self.0.system_ns)?;
        report.set(rt, "scope", self.0.scope)?;
        report.into_return(rt)
    }
}

/// Returns hardware counts, user and system CPU time in ns, and the counter scope.
#[native]
fn counters() -> Report {
    Report(pal::counters::read())
}

fn iterations(rt: &mut Rt, value: Option<&Value>, default: i64) -> Result<(Value, i64), Fault> {
    let Some(value) = value.copied().filter(|v| !v.is_none() && !v.is_undefined()) else {
        return Ok((int::from_i64(rt, default)?, default));
    };
    let n = if value.is_float() {
        let f = value.as_f64();
        // The upper bound is exclusive: i64::MAX rounds to 2^63 as a double.
        (f.fract() == 0.0 && (i64::MIN as f64..-(i64::MIN as f64)).contains(&f)).then_some(f as i64)
    } else {
        int::to_i64(value)
    };
    Ok((value, n.ok_or_else(|| Fault::type_error("iteration count must be a signed 64-bit integer"))?))
}

fn read_instructions() -> Result<u64, Fault> {
    pal::counters::instructions().ok_or_else(|| Fault::runtime("no instruction counter"))
}

/// Estimates instructions per iteration by calling fn(n1, *args) and fn(n2, *args).
/// The default iteration counts are 200,000 and 1,200,000.
#[native]
fn measure(rt: &mut Rt, function: Value, args: &[Value]) -> Result<f64, Fault> {
    let (first, n1) = iterations(rt, args.first(), 200_000)?;
    let (second, n2) = iterations(rt, args.get(1), 1_200_000)?;
    if n1 == n2 {
        return Err(Fault::value("iteration counts must differ"));
    }
    let rest = args.get(2..).unwrap_or_default();
    rooted(rt, rest.len() + 1, |rt, call_args| {
        call_args.copy_from_slice(1, rest);
        call_args.set(0, first);
        let before = read_instructions()?;
        rt.call(function, call_args)?;
        let c1 = i128::from(read_instructions()?) - i128::from(before);

        call_args.set(0, second);
        let before = read_instructions()?;
        rt.call(function, call_args)?;
        let c2 = i128::from(read_instructions()?) - i128::from(before);
        Ok((c2 - c1) as f64 / (i128::from(n2) - i128::from(n1)) as f64)
    })
}
