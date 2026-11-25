//! Script access to host counters and per-iteration cost measurement.

use abi::rooted;
use objects::{int, string};
use pal::counters::{Counter, Snapshot};
use vm::binding::{
    Array, Fault, Gc, IntoReturn, JavaScript, Language, MethodDef, Object, PyResult, Python, Rt,
    Str, Value, native,
};

/// Python counter natives.
pub(super) const PY: &[MethodDef] =
    &[instructions::PY, cycles::PY, counters::PY, measure::PY, measure_by::PY];
/// JavaScript counter natives.
pub(super) const JS: &[MethodDef] =
    &[instructions::JS, cycles::JS, counters::JS, measure::JS, measure_by::JS];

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

struct Report(Snapshot);

// Record keys are camel-cased by Object::set, but array elements are untouched.
fn js_key<'a>(key: &'a str, buffer: &'a mut [u8; 64]) -> &'a str {
    if !key.contains('_') {
        return key;
    }
    let mut upper = false;
    let mut len = 0;
    for byte in key.bytes() {
        if byte == b'_' {
            upper = true;
        } else {
            buffer[len] = if upper { byte.to_ascii_uppercase() } else { byte };
            len += 1;
            upper = false;
        }
    }
    std::str::from_utf8(&buffer[..len]).expect("counter keys are ASCII")
}

impl Report {
    fn into_object<L: Language>(self, rt: &mut Rt, javascript: bool) -> PyResult<Value> {
        let report = Object::<L>::new(rt)?;
        let available = Array::<L>::new(rt)?;
        let mut buffer = [0; 64];
        for &counter in Counter::ALL {
            let key = counter.key();
            let value = self.0.get(counter);
            report.set(rt, key, value)?;
            if value.is_some() {
                available.push(rt, if javascript { js_key(key, &mut buffer) } else { key })?;
            }
        }
        report.set(rt, "scope", self.0.scope)?;
        report.set(rt, "available", available)?;
        report.into_return(rt)
    }
}

impl IntoReturn<Python> for Report {
    fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
        self.into_object::<Python>(rt, false)
    }
}

impl IntoReturn<JavaScript> for Report {
    fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
        self.into_object::<JavaScript>(rt, true)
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
    let mut buffer = [0; 64];
    let counter = Counter::ALL
        .iter()
        .copied()
        .find(|c| matches(c.key()) || matches(js_key(c.key(), &mut buffer)))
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
