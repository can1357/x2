//! JS `Date`: a time value (milliseconds since the epoch, UTC, or `NaN`) in trailing field 0
//! of a native class that is, like the other native classes, its own `prototype`.
//!
//! The arithmetic is the specification's (ECMA-262 §21.4.1): `MakeTime`, `MakeDay`,
//! `MakeDate` and `TimeClip` in IEEE doubles, in its evaluation order, and the proleptic
//! Gregorian calendar for the year/month/day fields. Local time is the host's time zone
//! (`localtime_r`'s `tm_gmtoff` at each instant), and the clock is the system's wall clock.
//!
//! `Date.parse` accepts the Date Time String Format (date-only forms are UTC, date-time forms
//! without an offset are local; extra fraction digits are truncated to milliseconds), then
//! falls back to the forms of `toString`, `toUTCString` and the usual `Mon D YYYY [hh:mm[:ss]]
//! [GMT±hhmm]` variants, which are local unless they name a zone or offset.
//!
//! `new Date(...)` constructs through [`construct`]; the class itself, called without `new`,
//! answers the current time as a string (its `__new__` does so for the exact class, so a
//! subclass still allocates through `__new__` and initializes through `super`).

use std::time::{SystemTime, UNIX_EPOCH};

use abi::Value;
use objects::dict::{self, Dict};
use objects::string::Str;
use objects::typeobj::Type;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, attribute, descr, instance,
    typeops,
};

use super::ops_helpers::{get_prop, is_primitive, to_primitive};
use super::{
    arg, call_this, int_value, is_callable, is_js_instance, js_to_number, js_to_string, name,
    new_str, number_value, put, range_error, rust_text, type_error, type_namespace, type_rt, vm_of,
};
use crate::registry::TypeKey;

/// JS `Date`.
pub(super) static JS_DATE_TYPE: TypeKey = TypeKey::new("js.Date");

/// The time-value field.
const TIME: u32 = 0;

const MS_PER_SECOND: f64 = 1000.0;
const MS_PER_MINUTE: f64 = 60_000.0;
const MS_PER_HOUR: f64 = 3_600_000.0;
const MS_PER_DAY: f64 = 86_400_000.0;
/// The largest magnitude of a time value (±100,000,000 days).
const MAX_TIME: f64 = 8.64e15;
/// Years beyond this magnitude are far outside every valid time value.
const MAX_YEAR: f64 = 1.0e9;

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const WEEKDAY_NAMES: [&str; 7] = [
    "sunday",
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
];
const MONTH_NAMES: [&str; 12] = [
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
];
/// The zone names the fallback parser knows (UTC and the North American abbreviations), with
/// their offsets in minutes.
const ZONES: [(&str, i64); 12] = [
    ("gmt", 0),
    ("utc", 0),
    ("ut", 0),
    ("z", 0),
    ("est", -300),
    ("edt", -240),
    ("cst", -360),
    ("cdt", -300),
    ("mst", -420),
    ("mdt", -360),
    ("pst", -480),
    ("pdt", -420),
];

/// A method of `Date.prototype` taking `this` plus any arguments.
const fn method(
    name: &'static str,
    f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>,
) -> MethodDef {
    MethodDef::method(
        name,
        NativeFn::Positional {
            min: 0,
            max: NativeFn::VARARGS,
            f,
        },
    )
}

/// A static method of `Date`.
const fn static_fn(
    name: &'static str,
    f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>,
) -> MethodDef {
    MethodDef::static_method(
        name,
        NativeFn::Positional {
            min: 0,
            max: NativeFn::VARARGS,
            f,
        },
    )
}

static DATE_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Positional {
        min: 0,
        max: NativeFn::VARARGS,
        f: date_new,
    }),
    method("__init__", date_init),
    static_fn("now", date_now),
    static_fn("parse", date_parse),
    static_fn("UTC", date_utc),
    method("valueOf", get_time),
    method("getTime", get_time),
    method("getTimezoneOffset", get_timezone_offset),
    method("getFullYear", |rt, this, _| {
        get_field(rt, this, true, Field::Year)
    }),
    method("getUTCFullYear", |rt, this, _| {
        get_field(rt, this, false, Field::Year)
    }),
    method("getYear", get_year),
    method("getMonth", |rt, this, _| {
        get_field(rt, this, true, Field::Month)
    }),
    method("getUTCMonth", |rt, this, _| {
        get_field(rt, this, false, Field::Month)
    }),
    method("getDate", |rt, this, _| {
        get_field(rt, this, true, Field::Date)
    }),
    method("getUTCDate", |rt, this, _| {
        get_field(rt, this, false, Field::Date)
    }),
    method("getDay", |rt, this, _| {
        get_field(rt, this, true, Field::WeekDay)
    }),
    method("getUTCDay", |rt, this, _| {
        get_field(rt, this, false, Field::WeekDay)
    }),
    method("getHours", |rt, this, _| {
        get_field(rt, this, true, Field::Hours)
    }),
    method("getUTCHours", |rt, this, _| {
        get_field(rt, this, false, Field::Hours)
    }),
    method("getMinutes", |rt, this, _| {
        get_field(rt, this, true, Field::Minutes)
    }),
    method("getUTCMinutes", |rt, this, _| {
        get_field(rt, this, false, Field::Minutes)
    }),
    method("getSeconds", |rt, this, _| {
        get_field(rt, this, true, Field::Seconds)
    }),
    method("getUTCSeconds", |rt, this, _| {
        get_field(rt, this, false, Field::Seconds)
    }),
    method("getMilliseconds", |rt, this, _| {
        get_field(rt, this, true, Field::Milliseconds)
    }),
    method("getUTCMilliseconds", |rt, this, _| {
        get_field(rt, this, false, Field::Milliseconds)
    }),
    method("setTime", set_time),
    method("setMilliseconds", |rt, this, args| {
        set_fields(rt, this, args, true, 6, 1)
    }),
    method("setUTCMilliseconds", |rt, this, args| {
        set_fields(rt, this, args, false, 6, 1)
    }),
    method("setSeconds", |rt, this, args| {
        set_fields(rt, this, args, true, 5, 2)
    }),
    method("setUTCSeconds", |rt, this, args| {
        set_fields(rt, this, args, false, 5, 2)
    }),
    method("setMinutes", |rt, this, args| {
        set_fields(rt, this, args, true, 4, 3)
    }),
    method("setUTCMinutes", |rt, this, args| {
        set_fields(rt, this, args, false, 4, 3)
    }),
    method("setHours", |rt, this, args| {
        set_fields(rt, this, args, true, 3, 4)
    }),
    method("setUTCHours", |rt, this, args| {
        set_fields(rt, this, args, false, 3, 4)
    }),
    method("setDate", |rt, this, args| {
        set_fields(rt, this, args, true, 2, 1)
    }),
    method("setUTCDate", |rt, this, args| {
        set_fields(rt, this, args, false, 2, 1)
    }),
    method("setMonth", |rt, this, args| {
        set_fields(rt, this, args, true, 1, 2)
    }),
    method("setUTCMonth", |rt, this, args| {
        set_fields(rt, this, args, false, 1, 2)
    }),
    method("setFullYear", |rt, this, args| {
        set_fields(rt, this, args, true, 0, 3)
    }),
    method("setUTCFullYear", |rt, this, args| {
        set_fields(rt, this, args, false, 0, 3)
    }),
    method("setYear", set_year),
    method("toISOString", to_iso_string),
    method("toJSON", to_json),
    method("toString", |rt, this, _| {
        format_this(rt, this, Format::Full)
    }),
    method("toDateString", |rt, this, _| {
        format_this(rt, this, Format::Date)
    }),
    method("toTimeString", |rt, this, _| {
        format_this(rt, this, Format::Time)
    }),
    method("toUTCString", |rt, this, _| {
        format_this(rt, this, Format::Utc)
    }),
    method("toGMTString", |rt, this, _| {
        format_this(rt, this, Format::Utc)
    }),
    method("toLocaleString", |rt, this, _| {
        format_this(rt, this, Format::Locale)
    }),
    method("toLocaleDateString", |rt, this, _| {
        format_this(rt, this, Format::LocaleDate)
    }),
    method("toLocaleTimeString", |rt, this, _| {
        format_this(rt, this, Format::LocaleTime)
    }),
];

/// `Date.prototype[Symbol.toPrimitive]`, stored under the symbol only.
static TO_PRIMITIVE: MethodDef = MethodDef::method(
    "[Symbol.toPrimitive]",
    NativeFn::Positional {
        min: 1,
        max: NativeFn::VARARGS,
        f: date_to_primitive,
    },
);

/// Creates `Date` and adds it to the JS globals. Runs after `Symbol` exists.
///
/// # Errors
/// Allocation and type-creation failures; `SystemError` when `Symbol` is missing.
pub(super) fn install(rt: &mut Rt, globals: Gc<Dict>) -> PyResult<()> {
    let base = rt.ty(BuiltinType::Object);
    let mut layout = base.layout();
    layout.fields += 1;
    let ty = typeops::new_static_type(
        rt,
        &typeops::StaticTypeSpec {
            name: "Date",
            module: "js",
            doc: Some("The JavaScript Date class."),
            layout,
            flags: TypeFlags::BASE_TYPE,
            methods: DATE_METHODS,
        },
        &[base],
    )?;
    vm_of(rt).register_type(&JS_DATE_TYPE, ty);
    let namespace = type_namespace(ty);
    let class = ty.value(rt);
    let shown = new_str(rt, "Date")?;
    put(rt, namespace, "name", shown)?;
    put(rt, namespace, "length", int_value(7))?;
    put(rt, namespace, "prototype", class)?;
    let symbol_key = name(rt, "Symbol")?;
    let Some(symbol_ctor) = dict::lookup(rt, globals, symbol_key)? else {
        return Err(rt.raise(Exc::SystemError, "Symbol must exist before Date"));
    };
    let to_primitive_key = name(rt, "toPrimitive")?;
    let to_primitive_symbol = attribute::getattr(rt, symbol_ctor, to_primitive_key)?;
    let to_primitive = descr::from_method_def(rt, ty, &TO_PRIMITIVE)?;
    dict::setitem(rt, namespace, to_primitive_symbol, to_primitive)?;
    put(rt, globals, "Date", class)
}

/// `new Date(...)` when `ctor` is exactly `Date` (`None` for any other constructor; a
/// subclass constructs through its own `__new__` and `super`).
///
/// # Errors
/// Allocation failures and the argument conversions of the constructor.
pub(super) fn construct(rt: &mut Rt, ctor: Value, args: &[Value]) -> PyResult<Option<Value>> {
    let Some(ty) = type_rt(rt, &JS_DATE_TYPE) else {
        return Ok(None);
    };
    if ctor != ty.value(rt) {
        return Ok(None);
    }
    let obj = instance::new(rt, ty)?;
    date_init(rt, obj, args)?;
    Ok(Some(obj))
}

/// Whether `value` is a `Date` (or an instance of a subclass).
pub(super) fn is_date(rt: &Rt, value: Value) -> bool {
    is_js_instance(rt, value, &JS_DATE_TYPE)
}

// ---------------------------------------------------------------------------------------
// Construction and the static methods.
// ---------------------------------------------------------------------------------------

/// `__new__`: `Date(...)` without `new` is the current time as a string; a subclass gets a
/// fresh instance (holding `NaN` until its constructor runs).
fn date_new(rt: &mut Rt, cls: Value, _: &[Value]) -> PyResult<Value> {
    let Some(ty) = Gc::<Type>::downcast(cls) else {
        return Err(type_error(rt, "Date.__new__ needs a class"));
    };
    if type_rt(rt, &JS_DATE_TYPE).is_some_and(|exact| exact == ty) {
        let text = format_time(time_clip(now()), Format::Full);
        return new_str(rt, &text);
    }
    let obj = instance::new(rt, ty)?;
    instance::set_field(rt, obj, TIME, Value::from_f64(f64::NAN));
    Ok(obj)
}

/// The constructor: no argument is now; one is a `Date`'s time value, a string to parse or a
/// number; more are local year, month, date, hours, minutes, seconds and milliseconds.
fn date_init(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    if !is_date(rt, this) {
        return Err(type_error(rt, "this is not a Date object."));
    }
    let time = match args.len() {
        0 => time_clip(now()),
        1 => {
            let value = args[0];
            if is_date(rt, value) {
                time_value(rt, value)
            } else {
                let primitive = if is_primitive(value) {
                    value
                } else {
                    to_primitive(rt, value, super::ops_helpers::PrimitiveHint::Default)?
                };
                if let Some(text) = Gc::<Str>::exact(primitive) {
                    parse(&rust_text(text))
                } else {
                    time_clip(js_to_number(rt, primitive)?)
                }
            }
        }
        _ => {
            let fields = fields_of_args(rt, args)?;
            time_clip(utc_of_local(fields_to_time(&fields)))
        }
    };
    instance::set_field(rt, this, TIME, Value::from_f64(time));
    Ok(Value::NONE)
}

/// `Date.now()`.
fn date_now(_: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Ok(number_value(now()))
}

/// `Date.parse(string)`.
fn date_parse(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = js_to_string(rt, arg(args, 0))?;
    let text = Gc::<Str>::exact(text).map_or_else(String::new, rust_text);
    Ok(number_value(parse(&text)))
}

/// `Date.UTC(year, month = 0, date = 1, hours = 0, minutes = 0, seconds = 0, ms = 0)`.
fn date_utc(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let fields = fields_of_args(rt, args)?;
    Ok(number_value(time_clip(fields_to_time(&fields))))
}

/// The seven date fields of constructor-style arguments, converted in order; years 0–99 are
/// 1900–1999.
fn fields_of_args(rt: &mut Rt, args: &[Value]) -> PyResult<[f64; 7]> {
    let mut fields = [f64::NAN, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0];
    fields[0] = js_to_number(rt, arg(args, 0))?;
    for (index, &value) in args.iter().enumerate().take(7).skip(1) {
        fields[index] = js_to_number(rt, value)?;
    }
    if !fields[0].is_nan() {
        let year = to_integer(fields[0]);
        if (0.0..=99.0).contains(&year) {
            fields[0] = 1900.0 + year;
        }
    }
    Ok(fields)
}

thread_local! {
    /// The `Date.now()` that `bun:test`'s `setSystemTime`/fake timers set on this thread
    /// (Bun's `JSGlobalObject::overridenDateNow`); `NaN` is the real clock.
    static DATE_NOW_OVERRIDE: core::cell::Cell<f64> = const { core::cell::Cell::new(f64::NAN) };
}

/// Overrides this thread's wall clock with `ms` (`NaN` restores the real clock).
pub(super) fn set_now_override(ms: f64) {
    DATE_NOW_OVERRIDE.set(ms);
}

/// The wall clock, in milliseconds since the epoch: the override when one is set, else the
/// system clock in whole milliseconds.
fn now() -> f64 {
    let overridden = DATE_NOW_OVERRIDE.get();
    if !overridden.is_nan() {
        return overridden;
    }
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => elapsed.as_millis() as f64,
        Err(before) => -(before.duration().as_millis() as f64),
    }
}

// ---------------------------------------------------------------------------------------
// The specification's arithmetic.
// ---------------------------------------------------------------------------------------

/// `ToIntegerOrInfinity` of a number (`NaN` is 0, `-0` is `+0`).
fn to_integer(x: f64) -> f64 {
    if x.is_nan() { 0.0 } else { x.trunc() + 0.0 }
}

/// `MakeTime(hour, min, sec, ms)`.
fn make_time(hour: f64, min: f64, sec: f64, ms: f64) -> f64 {
    if !(hour.is_finite() && min.is_finite() && sec.is_finite() && ms.is_finite()) {
        return f64::NAN;
    }
    to_integer(hour) * MS_PER_HOUR
        + to_integer(min) * MS_PER_MINUTE
        + to_integer(sec) * MS_PER_SECOND
        + to_integer(ms)
}

/// `MakeDay(year, month, date)`: the day number of the first of the month plus `date - 1`.
fn make_day(year: f64, month: f64, date: f64) -> f64 {
    if !(year.is_finite() && month.is_finite() && date.is_finite()) {
        return f64::NAN;
    }
    let (year, month, date) = (to_integer(year), to_integer(month), to_integer(date));
    let whole_year = year + (month / 12.0).floor();
    if !whole_year.is_finite() || whole_year.abs() > MAX_YEAR {
        return f64::NAN;
    }
    let month_in_year = month.rem_euclid(12.0);
    let first = days_from_civil(whole_year as i64, month_in_year as i64 + 1, 1);
    first as f64 + date - 1.0
}

/// `MakeDate(day, time)`.
fn make_date(day: f64, time: f64) -> f64 {
    if !(day.is_finite() && time.is_finite()) {
        return f64::NAN;
    }
    let tv = day * MS_PER_DAY + time;
    if tv.is_finite() { tv } else { f64::NAN }
}

/// `TimeClip(time)`.
fn time_clip(time: f64) -> f64 {
    if !time.is_finite() || time.abs() > MAX_TIME {
        return f64::NAN;
    }
    to_integer(time)
}

/// The time value of the fields `[year, month, date, hours, minutes, seconds, ms]`.
fn fields_to_time(fields: &[f64; 7]) -> f64 {
    let day = make_day(fields[0], fields[1], fields[2]);
    let time = make_time(fields[3], fields[4], fields[5], fields[6]);
    make_date(day, time)
}

/// Days from 1970-01-01 to the proleptic Gregorian `year-month-day` (`month` 1–12).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The proleptic Gregorian `(year, month 1–12, day)` of a day number.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// Days in `month` (1–12) of `year`.
fn days_in_month(year: i64, month: i64) -> i64 {
    days_from_civil(if month == 12 { year + 1 } else { year }, month % 12 + 1, 1)
        - days_from_civil(year, month, 1)
}

/// The broken-down fields of a finite time value.
#[derive(Clone, Copy)]
struct Parts {
    year: i64,
    /// 0–11.
    month: i64,
    /// 1–31.
    date: i64,
    /// 0 (Sunday) – 6.
    week_day: i64,
    hours: i64,
    minutes: i64,
    seconds: i64,
    ms: i64,
}

impl Parts {
    fn of(time: f64) -> Self {
        let day = (time / MS_PER_DAY).floor();
        let within = (time - day * MS_PER_DAY) as i64;
        let day = day as i64;
        let (year, month, date) = civil_from_days(day);
        Self {
            year,
            month: month - 1,
            date,
            week_day: (day + 4).rem_euclid(7),
            hours: within / 3_600_000,
            minutes: within / 60_000 % 60,
            seconds: within / 1000 % 60,
            ms: within % 1000,
        }
    }

    /// `[year, month, date, hours, minutes, seconds, ms]` as numbers.
    fn fields(self) -> [f64; 7] {
        [
            self.year,
            self.month,
            self.date,
            self.hours,
            self.minutes,
            self.seconds,
            self.ms,
        ]
        .map(|v| v as f64)
    }
}

// ---------------------------------------------------------------------------------------
// Local time.
// ---------------------------------------------------------------------------------------

#[cfg(unix)]
unsafe extern "C" {
    fn tzset();
}

/// The host zone's offset from UTC at the instant `time` (ms), and its abbreviation.
#[cfg(unix)]
fn zone_at(time: f64) -> (f64, Option<String>) {
    static TZSET: std::sync::Once = std::sync::Once::new();
    // SAFETY: `tzset` only initializes libc's zone state, once.
    TZSET.call_once(|| unsafe { tzset() });
    let seconds = (time / MS_PER_SECOND).floor();
    if !seconds.is_finite() {
        return (0.0, None);
    }
    let seconds = seconds as libc::time_t;
    // SAFETY: `tm` is plain data, fully written by a successful `localtime_r`.
    let mut tm: libc::tm = unsafe { core::mem::zeroed() };
    // SAFETY: both pointers are valid for the call.
    if unsafe { libc::localtime_r(&raw const seconds, &raw mut tm) }.is_null() {
        return (0.0, None);
    }
    let abbreviation = if tm.tm_zone.is_null() {
        None
    } else {
        // SAFETY: a non-null `tm_zone` is a NUL-terminated string owned by libc.
        let text = unsafe { core::ffi::CStr::from_ptr(tm.tm_zone) };
        Some(text.to_string_lossy().into_owned()).filter(|name| !name.is_empty())
    };
    (tm.tm_gmtoff as f64 * MS_PER_SECOND, abbreviation)
}

/// UCRT supplies the local calendar fields but no offset; compare them to UTC's epoch.
#[cfg(windows)]
fn zone_at(time: f64) -> (f64, Option<String>) {
    use core::ffi::{CStr, c_char, c_int};
    use core::mem::MaybeUninit;
    use std::sync::Once;

    unsafe extern "C" {
        fn _tzset();
        fn _get_tzname(size: *mut usize, buffer: *mut c_char, len: usize, daylight: c_int) -> c_int;
    }

    static TZSET: Once = Once::new();
    // SAFETY: initializes UCRT's time-zone state.
    TZSET.call_once(|| unsafe { _tzset() });
    let seconds = (time / MS_PER_SECOND).floor();
    if !seconds.is_finite() {
        return (0.0, None);
    }
    let seconds = seconds as libc::time_t;
    let mut local = MaybeUninit::<libc::tm>::uninit();
    // SAFETY: both pointers refer to valid storage for the duration of the conversion.
    if unsafe { libc::localtime_s(local.as_mut_ptr(), &raw const seconds) } != 0 {
        return (0.0, None);
    }
    // SAFETY: the CRT initialized the calendar structure on success.
    let local = unsafe { local.assume_init() };
    let day = days_from_civil(
        i64::from(local.tm_year) + 1900,
        i64::from(local.tm_mon) + 1,
        i64::from(local.tm_mday),
    );
    let local_seconds = day * 86_400
        + i64::from(local.tm_hour) * 3_600
        + i64::from(local.tm_min) * 60
        + i64::from(local.tm_sec);
    let mut zone = [0u8; 128];
    let mut size = 0;
    // SAFETY: `zone` has the stated writable length; `_get_tzname` reports the status.
    let status = unsafe {
        _get_tzname(&raw mut size, zone.as_mut_ptr().cast(), zone.len(), i32::from(local.tm_isdst > 0))
    };
    let abbreviation = if status == 0 {
        CStr::from_bytes_until_nul(&zone)
            .ok()
            .filter(|name| !name.is_empty())
            .map(|name| name.to_string_lossy().into_owned())
    } else {
        None
    };
    ((local_seconds - seconds as i64) as f64 * MS_PER_SECOND, abbreviation)
}

/// The offset (ms) of local time from UTC at the instant `time`.
fn offset_at(time: f64) -> f64 {
    zone_at(time).0
}

/// `LocalTime(t)`.
fn local_time(time: f64) -> f64 {
    time + offset_at(time)
}

/// `UTC(t)` of a local time: of two instants showing it (a repeated hour) the earlier, and
/// for a skipped hour the instant using the offset before the transition.
fn utc_of_local(local: f64) -> f64 {
    if !local.is_finite() {
        return f64::NAN;
    }
    let first = offset_at(local);
    let second = offset_at(local - first);
    let fits = |offset: f64| offset_at(local - offset) == offset;
    let offset = match (fits(first), fits(second)) {
        (true, true) => first.max(second),
        (true, false) => first,
        (false, true) => second,
        (false, false) => first.min(second),
    };
    local - offset
}

// ---------------------------------------------------------------------------------------
// Prototype methods.
// ---------------------------------------------------------------------------------------

/// The time value of the `Date` `this`; a `TypeError` for any other receiver.
fn this_time(rt: &mut Rt, this: Value) -> PyResult<f64> {
    if !is_date(rt, this) {
        return Err(type_error(rt, "this is not a Date object."));
    }
    Ok(time_value(rt, this))
}

/// The time value stored in a `Date`.
pub(super) fn time_value(rt: &Rt, date: Value) -> f64 {
    let value = instance::field(rt, date, TIME);
    if value.is_float() {
        value.as_f64()
    } else if value.is_int() {
        value.as_int() as f64
    } else {
        f64::NAN
    }
}

/// Stores `time` in `this` and returns it.
fn store(rt: &mut Rt, this: Value, time: f64) -> Value {
    instance::set_field(rt, this, TIME, Value::from_f64(time));
    number_value(time)
}

fn get_time(rt: &mut Rt, this: Value, _: &[Value]) -> PyResult<Value> {
    Ok(number_value(this_time(rt, this)?))
}

fn get_timezone_offset(rt: &mut Rt, this: Value, _: &[Value]) -> PyResult<Value> {
    let time = this_time(rt, this)?;
    if time.is_nan() {
        return Ok(number_value(f64::NAN));
    }
    Ok(number_value((time - local_time(time)) / MS_PER_MINUTE))
}

/// The broken-down fields a getter reads.
#[derive(Clone, Copy)]
enum Field {
    Year,
    Month,
    Date,
    WeekDay,
    Hours,
    Minutes,
    Seconds,
    Milliseconds,
}

fn get_field(rt: &mut Rt, this: Value, local: bool, field: Field) -> PyResult<Value> {
    let time = this_time(rt, this)?;
    if time.is_nan() {
        return Ok(number_value(f64::NAN));
    }
    let parts = Parts::of(if local { local_time(time) } else { time });
    let value = match field {
        Field::Year => parts.year,
        Field::Month => parts.month,
        Field::Date => parts.date,
        Field::WeekDay => parts.week_day,
        Field::Hours => parts.hours,
        Field::Minutes => parts.minutes,
        Field::Seconds => parts.seconds,
        Field::Milliseconds => parts.ms,
    };
    Ok(int_value(value))
}

/// `getYear()` (Annex B): the local year minus 1900.
fn get_year(rt: &mut Rt, this: Value, _: &[Value]) -> PyResult<Value> {
    let time = this_time(rt, this)?;
    if time.is_nan() {
        return Ok(number_value(f64::NAN));
    }
    Ok(int_value(Parts::of(local_time(time)).year - 1900))
}

fn set_time(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    this_time(rt, this)?;
    let time = time_clip(js_to_number(rt, arg(args, 0))?);
    Ok(store(rt, this, time))
}

/// The `set…` methods: replaces up to `count` fields from index `first` of
/// `[year, month, date, hours, minutes, seconds, ms]` with the arguments (converted in order;
/// the first one always). A `NaN` time value stays `NaN`, except that the year setters start
/// from `+0`.
fn set_fields(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    local: bool,
    first: usize,
    count: usize,
) -> PyResult<Value> {
    let time = this_time(rt, this)?;
    let mut replacements = [0.0; 4];
    let given = args.len().clamp(1, count);
    for (index, slot) in replacements.iter_mut().enumerate().take(given) {
        *slot = js_to_number(rt, arg(args, index))?;
    }
    let time = if time.is_nan() {
        if first != 0 {
            return Ok(number_value(f64::NAN));
        }
        0.0
    } else if local {
        local_time(time)
    } else {
        time
    };
    let mut fields = Parts::of(time).fields();
    fields[first..first + given].copy_from_slice(&replacements[..given]);
    let updated = fields_to_time(&fields);
    let updated = time_clip(if local {
        utc_of_local(updated)
    } else {
        updated
    });
    Ok(store(rt, this, updated))
}

/// `setYear(year)` (Annex B): years 0–99 are 1900–1999.
fn set_year(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let time = this_time(rt, this)?;
    let year = js_to_number(rt, arg(args, 0))?;
    if year.is_nan() {
        return Ok(store(rt, this, f64::NAN));
    }
    let year = to_integer(year);
    let year = if (0.0..=99.0).contains(&year) {
        year + 1900.0
    } else {
        year
    };
    let local = if time.is_nan() { 0.0 } else { local_time(time) };
    let mut fields = Parts::of(local).fields();
    fields[0] = year;
    let updated = time_clip(utc_of_local(fields_to_time(&fields)));
    Ok(store(rt, this, updated))
}

fn to_iso_string(rt: &mut Rt, this: Value, _: &[Value]) -> PyResult<Value> {
    let time = this_time(rt, this)?;
    if time.is_nan() {
        return Err(range_error(rt, "Invalid time value"));
    }
    let parts = Parts::of(time);
    let year = if (0..=9999).contains(&parts.year) {
        format!("{:04}", parts.year)
    } else {
        format!(
            "{}{:06}",
            if parts.year < 0 { '-' } else { '+' },
            parts.year.abs()
        )
    };
    let text = format!(
        "{year}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        parts.month + 1,
        parts.date,
        parts.hours,
        parts.minutes,
        parts.seconds,
        parts.ms
    );
    new_str(rt, &text)
}

/// `toJSON(key)`: `null` for a non-finite time value, else `this.toISOString()`.
fn to_json(rt: &mut Rt, this: Value, _: &[Value]) -> PyResult<Value> {
    if this.is_none() || this.is_undefined() {
        return Err(type_error(rt, "Cannot convert undefined or null to object"));
    }
    let primitive = if is_primitive(this) {
        this
    } else {
        to_primitive(rt, this, super::ops_helpers::PrimitiveHint::Number)?
    };
    if (primitive.is_int() || primitive.is_float()) && !js_to_number(rt, primitive)?.is_finite() {
        return Ok(Value::NONE);
    }
    let key = name(rt, "toISOString")?;
    let method = get_prop(rt, this, key)?;
    if !is_callable(rt, method) {
        return Err(type_error(rt, "toISOString is not a function"));
    }
    call_this(rt, method, this, &[])
}

/// `[Symbol.toPrimitive](hint)`: `"string"` and `"default"` try `toString` first, `"number"`
/// tries `valueOf` first.
fn date_to_primitive(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    if is_primitive(this) {
        return Err(type_error(
            rt,
            "Date.prototype[Symbol.toPrimitive] called on a non-object",
        ));
    }
    let hint = Gc::<Str>::exact(arg(args, 0)).map(rust_text);
    let order = match hint.as_deref() {
        Some("string" | "default") => ["toString", "valueOf"],
        Some("number") => ["valueOf", "toString"],
        _ => return Err(type_error(rt, "Invalid hint")),
    };
    for method_name in order {
        let key = new_str(rt, method_name)?;
        let method = get_prop(rt, this, key)?;
        if is_callable(rt, method) {
            let result = call_this(rt, method, this, &[])?;
            if is_primitive(result) {
                return Ok(result);
            }
        }
    }
    Err(type_error(rt, "Cannot convert object to primitive value"))
}

// ---------------------------------------------------------------------------------------
// Formatting.
// ---------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Format {
    /// `toString`: `Sat Jan 01 2000 00:00:00 GMT+0100 (CET)`.
    Full,
    /// `toDateString`: `Sat Jan 01 2000`.
    Date,
    /// `toTimeString`: `00:00:00 GMT+0100 (CET)`.
    Time,
    /// `toUTCString`: `Sat, 01 Jan 2000 00:00:00 GMT`.
    Utc,
    /// `toLocaleString`: `1/1/2000, 12:00:00 AM`.
    Locale,
    /// `toLocaleDateString`: `1/1/2000`.
    LocaleDate,
    /// `toLocaleTimeString`: `12:00:00 AM`.
    LocaleTime,
}

fn format_this(rt: &mut Rt, this: Value, format: Format) -> PyResult<Value> {
    let time = this_time(rt, this)?;
    let text = format_time(time, format);
    new_str(rt, &text)
}

/// A year as `toString` shows it: at least four digits, `-` before a negative one.
fn year_text(year: i64) -> String {
    if year < 0 {
        format!("-{:04}", -year)
    } else {
        format!("{year:04}")
    }
}

fn format_time(time: f64, format: Format) -> String {
    if time.is_nan() {
        return "Invalid Date".to_owned();
    }
    let (offset, abbreviation) = zone_at(time);
    let p = Parts::of(time + offset);
    let date = || {
        format!(
            "{} {} {:02} {}",
            WEEKDAYS[p.week_day as usize],
            MONTHS[p.month as usize],
            p.date,
            year_text(p.year)
        )
    };
    let clock = || {
        let minutes = (offset / MS_PER_MINUTE) as i64;
        let sign = if minutes < 0 { '-' } else { '+' };
        let zone = abbreviation
            .as_deref()
            .map_or_else(String::new, |name| format!(" ({name})"));
        format!(
            "{:02}:{:02}:{:02} GMT{sign}{:02}{:02}{zone}",
            p.hours,
            p.minutes,
            p.seconds,
            minutes.abs() / 60,
            minutes.abs() % 60
        )
    };
    let locale_date = || format!("{}/{}/{}", p.month + 1, p.date, p.year);
    let locale_time = || {
        let hour12 = if p.hours % 12 == 0 { 12 } else { p.hours % 12 };
        let meridiem = if p.hours < 12 { "AM" } else { "PM" };
        format!("{hour12}:{:02}:{:02} {meridiem}", p.minutes, p.seconds)
    };
    match format {
        Format::Full => format!("{} {}", date(), clock()),
        Format::Date => date(),
        Format::Time => clock(),
        Format::Locale => format!("{}, {}", locale_date(), locale_time()),
        Format::LocaleDate => locale_date(),
        Format::LocaleTime => locale_time(),
        Format::Utc => utc_string(time),
    }
}

/// `toUTCString` of a finite time value.
fn utc_string(time: f64) -> String {
    let p = Parts::of(time);
    format!(
        "{}, {:02} {} {} {:02}:{:02}:{:02} GMT",
        WEEKDAYS[p.week_day as usize],
        p.date,
        MONTHS[p.month as usize],
        year_text(p.year),
        p.hours,
        p.minutes,
        p.seconds
    )
}

// ---------------------------------------------------------------------------------------
// Parsing.
// ---------------------------------------------------------------------------------------

/// `Date.parse`: the time value of `text`, `NaN` when it is not a recognized date.
fn parse(text: &str) -> f64 {
    let text = text.trim();
    parse_iso(text.as_bytes())
        .or_else(|| parse_fallback(text.as_bytes()))
        .map_or(f64::NAN, time_clip)
}

/// A cursor over ASCII bytes.
struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Cursor<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn peek_at(&self, ahead: usize) -> Option<u8> {
        self.bytes.get(self.at + ahead).copied()
    }

    fn eat(&mut self, byte: u8) -> bool {
        if self.peek() == Some(byte) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    /// Exactly `count` digits.
    fn digits(&mut self, count: usize) -> Option<i64> {
        let digits = self.bytes.get(self.at..self.at + count)?;
        if !digits.iter().all(u8::is_ascii_digit) {
            return None;
        }
        self.at += count;
        Some(digits.iter().fold(0, |n, &d| n * 10 + i64::from(d - b'0')))
    }

    /// One or more digits, with their count.
    fn number(&mut self) -> Option<(i64, usize)> {
        let start = self.at;
        let mut value: i64 = 0;
        while let Some(digit) = self.peek().filter(u8::is_ascii_digit) {
            value = value
                .saturating_mul(10)
                .saturating_add(i64::from(digit - b'0'));
            self.at += 1;
        }
        (self.at > start).then_some((value, self.at - start))
    }

    /// Milliseconds from fraction digits: the first three, later ones truncated.
    fn fraction(&mut self) -> Option<i64> {
        let start = self.at;
        let mut ms = 0;
        while let Some(digit) = self.peek().filter(u8::is_ascii_digit) {
            if self.at - start < 3 {
                ms = ms * 10 + i64::from(digit - b'0');
            }
            self.at += 1;
        }
        match self.at - start {
            0 => None,
            1 => Some(ms * 100),
            2 => Some(ms * 10),
            _ => Some(ms),
        }
    }
}

/// Checks the ranges of a date and time; `hours` 24 only as `24:00:00.000`.
fn valid_fields(
    year: i64,
    month: i64,
    day: i64,
    hours: i64,
    minutes: i64,
    seconds: i64,
    ms: i64,
) -> bool {
    (1..=12).contains(&month)
        && day >= 1
        && day <= days_in_month(year, month)
        && (0..=24).contains(&hours)
        && (0..=59).contains(&minutes)
        && (0..=59).contains(&seconds)
        && (hours < 24 || minutes == 0 && seconds == 0 && ms == 0)
}

/// The time value of fields (`month` 1–12), less `offset` minutes, or local when `None`.
fn compose(fields: [i64; 7], offset: Option<i64>) -> f64 {
    let [year, month, day, hours, minutes, seconds, ms] = fields;
    let local = make_date(
        make_day(year as f64, (month - 1) as f64, day as f64),
        make_time(hours as f64, minutes as f64, seconds as f64, ms as f64),
    );
    match offset {
        Some(offset) => local - offset as f64 * MS_PER_MINUTE,
        None => utc_of_local(local),
    }
}

/// The Date Time String Format: `YYYY[-MM[-DD]][THH:mm[:ss[.sss]][Z|±HH:mm]]`, with `±YYYYYY`
/// expanded years.
fn parse_iso(bytes: &[u8]) -> Option<f64> {
    let mut c = Cursor { bytes, at: 0 };
    let year = match c.peek()? {
        sign @ (b'+' | b'-') => {
            c.at += 1;
            let year = c.digits(6)?;
            if sign == b'-' {
                if year == 0 {
                    return None;
                }
                -year
            } else {
                year
            }
        }
        _ => c.digits(4)?,
    };
    let (mut month, mut day) = (1, 1);
    if c.eat(b'-') {
        month = c.digits(2)?;
        if c.eat(b'-') {
            day = c.digits(2)?;
        }
    }
    let (mut hours, mut minutes, mut seconds, mut ms) = (0, 0, 0, 0);
    let mut offset = Some(0);
    if c.eat(b'T') {
        hours = c.digits(2)?;
        if !c.eat(b':') {
            return None;
        }
        minutes = c.digits(2)?;
        if c.eat(b':') {
            seconds = c.digits(2)?;
            if c.eat(b'.') {
                ms = c.fraction()?;
            }
        }
        offset = match c.peek() {
            Some(b'Z') => {
                c.at += 1;
                Some(0)
            }
            Some(sign @ (b'+' | b'-')) => {
                c.at += 1;
                let zone_hours = c.digits(2)?;
                c.eat(b':');
                let zone_minutes = c.digits(2)?;
                if zone_hours > 23 || zone_minutes > 59 {
                    return None;
                }
                let total = zone_hours * 60 + zone_minutes;
                Some(if sign == b'-' { -total } else { total })
            }
            _ => None,
        };
    }
    if c.at != bytes.len() || !valid_fields(year, month, day, hours, minutes, seconds, ms) {
        return None;
    }
    Some(compose(
        [year, month, day, hours, minutes, seconds, ms],
        offset,
    ))
}

/// The fallback format: the output of `toString`/`toUTCString` and the common
/// `[Weekday] Mon D YYYY`, `D Mon YYYY`, `M/D/YYYY` or `YYYY-MM-DD` dates with an optional
/// `hh:mm[:ss[.sss]] [AM|PM]` time and `GMT`/`UTC`/`Z`, a zone abbreviation, or `±hh[:]mm`.
/// Parenthesized comments are skipped.
fn parse_fallback(bytes: &[u8]) -> Option<f64> {
    let mut c = Cursor { bytes, at: 0 };
    let mut fields = Fallback::default();
    while let Some(byte) = c.peek() {
        match byte {
            b' ' | b'\t' | b'\n' | b'\r' | b',' | b'.' => c.at += 1,
            b'(' => skip_comment(&mut c),
            b'+' | b'-' if c.peek_at(1).is_some_and(|d| d.is_ascii_digit()) => {
                c.at += 1;
                fields.signed(&mut c, byte == b'-')?;
            }
            b'0'..=b'9' => fields.number(&mut c)?,
            b'A'..=b'Z' | b'a'..=b'z' => fields.word(&mut c)?,
            _ => return None,
        }
    }
    fields.finish()
}

/// Skips a parenthesized comment, nested parentheses included.
fn skip_comment(c: &mut Cursor<'_>) {
    let mut depth = 0;
    while let Some(byte) = c.peek() {
        c.at += 1;
        match byte {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return;
                }
            }
            _ => {}
        }
    }
}

/// What the fallback parser has read so far.
#[derive(Default)]
struct Fallback {
    /// The year and its digit count (two digits or fewer is a year of 1950–2049).
    year: Option<(i64, usize)>,
    /// 1–12.
    month: Option<i64>,
    day: Option<i64>,
    /// Hours, minutes, seconds and milliseconds.
    time: Option<(i64, i64, i64, i64)>,
    /// Minutes east of UTC; local time when `None`.
    offset: Option<i64>,
    /// `Some(true)` after `PM`.
    meridiem: Option<bool>,
}

impl Fallback {
    /// After a sign: a zone offset once a time or zone name was read, else a negative year.
    fn signed(&mut self, c: &mut Cursor<'_>, negative: bool) -> Option<()> {
        let (value, count) = c.number()?;
        if self.time.is_some() || self.offset.is_some() {
            let minutes = if count <= 2 && c.eat(b':') {
                value * 60 + c.digits(2)?
            } else if count <= 2 {
                value * 60
            } else if count == 4 {
                value / 100 * 60 + value % 100
            } else {
                return None;
            };
            if minutes >= 24 * 60 {
                return None;
            }
            self.offset =
                Some(self.offset.unwrap_or(0) + if negative { -minutes } else { minutes });
        } else if negative && self.year.is_none() {
            self.year = Some((-value, count.max(3)));
        } else {
            return None;
        }
        Some(())
    }

    /// A number: a time when `:` follows, a numeric date when `/` or `-` does, else a day or
    /// a year.
    fn number(&mut self, c: &mut Cursor<'_>) -> Option<()> {
        let (value, count) = c.number()?;
        if c.eat(b':') {
            if self.time.is_some() {
                return None;
            }
            let minutes = c.digits(2)?;
            let (mut seconds, mut ms) = (0, 0);
            if c.eat(b':') {
                seconds = c.digits(2)?;
                if c.peek() == Some(b'.') && c.peek_at(1).is_some_and(|d| d.is_ascii_digit()) {
                    c.at += 1;
                    ms = c.fraction()?;
                }
            }
            self.time = Some((value, minutes, seconds, ms));
        } else if let Some(separator @ (b'/' | b'-')) = c.peek()
            && c.peek_at(1).is_some_and(|d| d.is_ascii_digit())
            && self.year.is_none()
            && self.month.is_none()
        {
            c.at += 1;
            let (second, _) = c.number()?;
            let third = if c.eat(separator) {
                Some(c.number()?)
            } else {
                None
            };
            if count >= 3 {
                self.year = Some((value, count));
                self.month = Some(second);
                self.day = Some(third.map_or(1, |(day, _)| day));
            } else {
                self.month = Some(value);
                self.day = Some(second);
                self.year = Some(third?);
            }
        } else if count >= 3 || value > 31 || self.day.is_some() {
            if self.year.is_some() {
                return None;
            }
            self.year = Some((value, count));
        } else {
            self.day = Some(value);
        }
        Some(())
    }

    /// A word: `AM`/`PM`, a zone, a month or a weekday name (three letters at least).
    fn word(&mut self, c: &mut Cursor<'_>) -> Option<()> {
        let start = c.at;
        while c.peek().is_some_and(|b| b.is_ascii_alphabetic()) {
            c.at += 1;
        }
        let word = core::str::from_utf8(&c.bytes[start..c.at])
            .ok()?
            .to_ascii_lowercase();
        let named = |names: &[&str]| {
            (word.len() >= 3)
                .then(|| {
                    names
                        .iter()
                        .position(|full| full.starts_with(word.as_str()))
                })
                .flatten()
        };
        if word == "am" || word == "pm" {
            self.meridiem = Some(word == "pm");
        } else if let Some(&(_, minutes)) = ZONES.iter().find(|(zone, _)| *zone == word) {
            self.offset = Some(minutes);
        } else if let Some(index) = named(&MONTH_NAMES) {
            if self.month.is_some() {
                return None;
            }
            self.month = Some(index as i64 + 1);
        } else if named(&WEEKDAY_NAMES).is_none() {
            return None;
        }
        Some(())
    }

    fn finish(self) -> Option<f64> {
        let (year, digits) = self.year?;
        let year = match year {
            0..50 if digits <= 2 => year + 2000,
            50..100 if digits <= 2 => year + 1900,
            _ => year,
        };
        let month = self.month?;
        let day = self.day.unwrap_or(1);
        let (mut hours, minutes, seconds, ms) = self.time.unwrap_or((0, 0, 0, 0));
        if let Some(pm) = self.meridiem {
            if !(1..=12).contains(&hours) {
                return None;
            }
            hours = hours % 12 + if pm { 12 } else { 0 };
        }
        if !(1..=31).contains(&day) || !valid_fields(year, month, 1, hours, minutes, seconds, ms) {
            return None;
        }
        Some(compose(
            [year, month, day, hours, minutes, seconds, ms],
            self.offset,
        ))
    }
}
