//! Script access to host counters and per-iteration cost measurement.

use abi::rooted;
use objects::{int, string};
use pal::counters::{Counter, Snapshot};
use vm::binding::{
    Array, Export, Fault, Gc, IntoReturn, Language, Object, PyResult, Rt, Str, Value, camel_str,
    exports, native,
};

/// Counter natives exported to both languages.
pub(super) static EXPORTS: &[Export] = exports![instructions, cycles, counters, measure, measure_by];

/// Returns retired instructions, or None when the counter is unavailable.
#[native(leaf)]
fn instructions() -> Option<u64> {
    pal::counters::instructions()
}

/// Returns CPU cycles, or None when the counter is unavailable.
#[native(leaf)]
fn cycles() -> Option<u64> {
    pal::counters::cycles()
}

struct Report(Snapshot);

impl<L: Language> IntoReturn<L> for Report {
    fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
        let report = Object::<L>::new(rt)?;
        let available = Array::<L>::new(rt)?;
        for &counter in Counter::ALL {
            let key = counter.key();
            let value = self.0.get(counter);
            report.set(rt, key, value)?;
            if value.is_some() {
                if L::JS {
                    available.push(rt, camel_str(key))?;
                } else {
                    available.push(rt, key)?;
                }
            }
        }
        report.set(rt, "scope", self.0.scope)?;
        report.set(rt, "available", available)?;
        report.into_return(rt)
    }
}

/// Returns performance counters, their scope, and the names of available counters.
/// Unavailable counters are None.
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

/// Estimates instructions per iteration from fn(n1, *args) and fn(n2, *args).
/// Calls fn(n1, *args) first as an unmeasured warm-up for start-up and compilation.
/// The default iteration counts are 200,000 and 1,200,000.
#[native]
fn measure(rt: &mut Rt, function: Value, args: &[Value]) -> Result<f64, Fault> {
    measure_counter(rt, Counter::Instructions, function, args)
}

/// Like measure, including the unmeasured warm-up, but for a named counter.
/// Accepts the snake_case or camelCase counter name from counters().
#[native(validate)]
fn measure_by(rt: &mut Rt, counter: Gc<Str>, function: Value, args: &[Value]) -> Result<f64, Fault> {
    let matches = |key: &str| string::code_points(counter).eq(key.bytes().map(u32::from));
    let counter = Counter::ALL
        .iter()
        .copied()
        .find(|c| matches(c.key()) || matches(&camel_str(c.key())))
        .ok_or_else(|| Fault::value("unknown performance counter"))?;
    measure_counter(rt, counter, function, args)
}

fn measure_counter(
    rt: &mut Rt,
    counter: Counter,
    function: Value,
    args: &[Value],
) -> Result<f64, Fault> {
    let (first, n1) = iterations(rt, args.first(), 200_000)?;
    let (second, n2) = iterations(rt, args.get(1), 1_200_000)?;
    if n1 == n2 {
        return Err(Fault::value("iteration counts must differ"));
    }
    let count = || {
        counter.read().ok_or_else(|| match counter {
            Counter::Instructions => Fault::runtime("no instruction counter"),
            _ => Fault::runtime(format!("no {} counter", counter.key())),
        })
    };
    count()?;
    let rest = args.get(2..).unwrap_or_default();
    rooted(rt, rest.len() + 1, |rt, call_args| {
        call_args.copy_from_slice(1, rest);
        call_args.set(0, first);
        rt.call(function, call_args)?; // Warm up without charging start-up or compilation.

        let before = count()?;
        rt.call(function, call_args)?;
        let c1 = i128::from(count()?) - i128::from(before);

        call_args.set(0, second);
        let before = count()?;
        rt.call(function, call_args)?;
        let c2 = i128::from(count()?) - i128::from(before);
        Ok((c2 - c1) as f64 / (i128::from(n2) - i128::from(n1)) as f64)
    })
}
