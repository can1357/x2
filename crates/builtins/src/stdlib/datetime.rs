//! Native `_datetime`: the pure-Python `_pydatetime` types, with `datetime.__repr__` printing
//! `fold=1` before `tzinfo=` as CPython's C accelerator does (`_pydatetime` prints them in the
//! other order), and `date`, `time` and `datetime.fromisoformat` running a port of the C
//! accelerator's ISO 8601 parser, so their accepted inputs and error messages are the C module's.

use abi::Value;
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, attribute, call, descr, int,
    intern, number, repr, string,
};
use vm::{TypeKey, VmThread};

/// Registry identity of `datetime.timezone` (`_pydatetime.timezone`).
pub static TIMEZONE_TYPE: TypeKey = TypeKey::new("_datetime.timezone");
/// Registry identity of `datetime.timedelta` (`_pydatetime.timedelta`).
pub static TIMEDELTA_TYPE: TypeKey = TypeKey::new("_datetime.timedelta");
/// Registry identity of `datetime.datetime` (`_pydatetime.datetime`).
static DATETIME_TYPE: TypeKey = TypeKey::new("_datetime.datetime");

/// The names `datetime.py` star-imports: `_pydatetime.__all__`.
const NAMES: [&str; 9] = [
    "date",
    "datetime",
    "time",
    "timedelta",
    "timezone",
    "tzinfo",
    "MINYEAR",
    "MAXYEAR",
    "UTC",
];

fn attr(rt: &mut Rt, object: Value, name: &'static str) -> PyResult<Value> {
    let key = intern::intern_static(rt, name)?;
    attribute::getattr(rt, object, key)
}

fn text(value: Value) -> String {
    Gc::<string::Str>::downcast(value).map_or_else(String::new, |text| text.to_string())
}

fn pure_module(rt: &mut Rt) -> PyResult<Value> {
    // SAFETY: native functions run on the runtime embedded in their VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let name = intern::intern_static(&mut vm.rt, "_pydatetime")?;
    vm::import::import_name(
        vm,
        name,
        Value::NONE,
        Value::NONE,
        Value::NONE,
        Value::int(0).expect("zero"),
    )
}

/// `datetime.__repr__` with the C accelerator's argument order.
fn datetime_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let mut fields = Vec::with_capacity(7);
    for name in [
        "_year",
        "_month",
        "_day",
        "_hour",
        "_minute",
        "_second",
        "_microsecond",
    ] {
        let value = attr(rt, this, name)?;
        let value = number::index(rt, value)?;
        fields.push(int::to_i64(value).unwrap_or(0));
    }
    // Trailing zero microseconds, then a zero second, are omitted.
    for _ in 0..2 {
        if fields.last() == Some(&0) {
            fields.pop();
        }
    }
    let class = attr(rt, this, "__class__")?;
    // `_pydatetime._get_class_module`, without importing `_pydatetime` (tests block it).
    let module_name = attr(rt, class, "__module__")?;
    let prefix = if text(module_name) == "datetime" {
        "datetime."
    } else {
        ""
    };
    let qualname = attr(rt, class, "__qualname__")?;
    let arguments: Vec<String> = fields.iter().map(i64::to_string).collect();
    let mut result = format!(
        "{}{}({}",
        prefix,
        text(qualname),
        arguments.join(", ")
    );
    let fold = attr(rt, this, "_fold")?;
    if number::truthy(rt, fold)? {
        result.push_str(", fold=1");
    }
    let tzinfo = attr(rt, this, "_tzinfo")?;
    if !tzinfo.is_none() {
        let shown = repr::repr(rt, tzinfo)?;
        result.push_str(", tzinfo=");
        result.push_str(&text(shown));
    }
    result.push(')');
    string::from_str(rt, &result)
}

static DATETIME_REPR: MethodDef =
    MethodDef::method("__repr__", NativeFn::NoArgs(datetime_repr)).with_doc("Return repr(self).");

/// `_days_in_month` of `_datetimemodule.c`, indexed by month.
const DAYS_IN_MONTH: [i32; 13] = [0, 31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
/// `_days_before_month` of `_datetimemodule.c`, indexed by month.
const DAYS_BEFORE_MONTH: [i32; 13] = [0, 0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
/// Days in 4, 100 and 400 Gregorian years.
const DI4Y: i32 = 1461;
const DI100Y: i32 = 36524;
const DI400Y: i32 = 146_097;
const MINYEAR: i32 = 1;
const MAXYEAR: i32 = 9999;
const MIDNIGHT_ERROR: &str = "minute, second, and microsecond must be 0 when hour is 24";

const fn is_leap(year: i32) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

const fn days_in_month(year: i32, month: i32) -> i32 {
    if month == 2 && is_leap(year) {
        29
    } else {
        DAYS_IN_MONTH[month as usize]
    }
}

const fn ymd_to_ord(year: i32, month: i32, day: i32) -> i32 {
    let y = year - 1;
    let leap_day = (month > 2 && is_leap(year)) as i32;
    y * 365 + y / 4 - y / 100 + y / 400 + DAYS_BEFORE_MONTH[month as usize] + leap_day + day
}

/// `ord_to_ymd`: the date of a proleptic Gregorian ordinal (1 is 0001-01-01).
const fn ord_to_ymd(ordinal: i32) -> (i32, i32, i32) {
    let ordinal = ordinal - 1;
    let n400 = ordinal / DI400Y;
    let n = ordinal % DI400Y;
    let n100 = n / DI100Y;
    let n = n % DI100Y;
    let n4 = n / DI4Y;
    let n = n % DI4Y;
    let n1 = n / 365;
    let n = n % 365;
    let year = n400 * 400 + 1 + n100 * 100 + n4 * 4 + n1;
    if n1 == 4 || n100 == 4 {
        return (year - 1, 12, 31);
    }
    let leap = n1 == 3 && (n4 != 24 || n100 == 3);
    let mut month = (n + 50) >> 5;
    let mut preceding = DAYS_BEFORE_MONTH[month as usize] + (month > 2 && leap) as i32;
    if preceding > n {
        month -= 1;
        preceding -= days_in_month(year, month);
    }
    (year, month, n - preceding + 1)
}

/// `iso_to_ymd`: the date of an ISO year, week and weekday, or the C status code (-2 week,
/// -3 weekday, -4 year).
const fn iso_to_ymd(iso_year: i32, iso_week: i32, iso_day: i32) -> Result<(i32, i32, i32), i32> {
    if iso_year < MINYEAR || iso_year > MAXYEAR {
        return Err(-4);
    }
    if iso_week <= 0 || iso_week >= 53 {
        let first_weekday = (ymd_to_ord(iso_year, 1, 1) + 6) % 7;
        let long_year = first_weekday == 3 || (first_weekday == 2 && is_leap(iso_year));
        if !(iso_week == 53 && long_year) {
            return Err(-2);
        }
    }
    if iso_day <= 0 || iso_day >= 8 {
        return Err(-3);
    }
    let first_day = ymd_to_ord(iso_year, 1, 1);
    let first_weekday = (first_day + 6) % 7;
    let mut week1_monday = first_day - first_weekday;
    if first_weekday > 3 {
        week1_monday += 7;
    }
    Ok(ord_to_ymd(week1_monday + (iso_week - 1) * 7 + iso_day - 1))
}

/// Byte `at` of the UTF-8 text, or NUL past its end: the C parser reads a NUL-terminated buffer.
fn byte(text: &[u8], at: usize) -> u8 {
    text.get(at).copied().unwrap_or(0)
}

/// `parse_digits`: appends `count` decimal digits at `*at` to `*value`; false at a non-digit.
fn parse_digits(text: &[u8], at: &mut usize, count: usize, value: &mut i32) -> bool {
    for _ in 0..count {
        let digit = byte(text, *at).wrapping_sub(b'0');
        *at += 1;
        if digit > 9 {
            return false;
        }
        *value = *value * 10 + i32::from(digit);
    }
    true
}

/// `parse_isoformat_date` over the first `len` bytes (it may read past them, as C does).
fn parse_isoformat_date(text: &[u8], len: usize) -> Option<(i32, i32, i32)> {
    let mut at = 0;
    let (mut year, mut month, mut day) = (0, 0, 0);
    if !parse_digits(text, &mut at, 4, &mut year) {
        return None;
    }
    let separator = byte(text, at) == b'-';
    if separator {
        at += 1;
    }
    if byte(text, at) == b'W' {
        at += 1;
        let (mut week, mut weekday) = (0, 0);
        if !parse_digits(text, &mut at, 2, &mut week) {
            return None;
        }
        if at < len {
            if separator {
                let mark = byte(text, at);
                at += 1;
                if mark != b'-' {
                    return None;
                }
            }
            if !parse_digits(text, &mut at, 1, &mut weekday) {
                return None;
            }
        } else {
            weekday = 1;
        }
        return iso_to_ymd(year, week, weekday).ok();
    }
    if !parse_digits(text, &mut at, 2, &mut month) {
        return None;
    }
    if separator {
        let mark = byte(text, at);
        at += 1;
        if mark != b'-' {
            return None;
        }
    }
    parse_digits(text, &mut at, 2, &mut day).then_some((year, month, day))
}

/// `parse_hh_mm_ss_ff` over `text[start..end]`: hour, minute, second and microsecond (filled as
/// far as parsing got) and the C status: negative on a malformed field, 1 when text follows.
fn parse_hh_mm_ss_ff(text: &[u8], start: usize, end: usize) -> ([i32; 4], i32) {
    const CORRECTION: [i32; 5] = [100_000, 10_000, 1000, 100, 10];
    let mut fields = [0; 4];
    let mut at = start;
    let mut has_separator = true;
    for index in 0..3 {
        if !parse_digits(text, &mut at, 2, &mut fields[index]) {
            return (fields, -3);
        }
        let mark = byte(text, at);
        at += 1;
        if index == 0 {
            has_separator = mark == b':';
        }
        if mark == b'.' || mark == b',' {
            if index < 2 || at >= end {
                return (fields, -3);
            }
            break;
        } else if at >= end {
            return (fields, i32::from(mark != 0));
        } else if has_separator && mark == b':' {
            if index == 2 {
                return (fields, -4);
            }
        } else if !has_separator {
            at -= 1;
        } else {
            return (fields, -4);
        }
    }
    let to_parse = end.saturating_sub(at).min(6);
    if !parse_digits(text, &mut at, to_parse, &mut fields[3]) {
        return (fields, -3);
    }
    if let Some(&factor) = CORRECTION.get(to_parse.wrapping_sub(1)) {
        fields[3] *= factor;
    }
    while byte(text, at).is_ascii_digit() {
        at += 1;
    }
    (fields, i32::from(byte(text, at) != 0))
}

/// Why the C parser rejected an ISO 8601 string.
enum IsoError {
    /// `Invalid isoformat string: %R`.
    Invalid,
    /// A UTC offset field out of range: `check_time_args`'s message.
    Range(String),
}

/// `check_time_args` for the fields of a UTC offset.
fn check_time_fields(fields: [i32; 4]) -> Result<(), IsoError> {
    let [hour, minute, second, microsecond] = fields;
    let message = if !(0..=23).contains(&hour) {
        format!("hour must be in 0..23, not {hour}")
    } else if !(0..=59).contains(&minute) {
        format!("minute must be in 0..59, not {minute}")
    } else if !(0..=59).contains(&second) {
        format!("second must be in 0..59, not {second}")
    } else if !(0..=999_999).contains(&microsecond) {
        format!("microsecond must be in 0..999999, not {microsecond}")
    } else {
        return Ok(());
    };
    Err(IsoError::Range(message))
}

/// Parsed time fields and the UTC offset (seconds, microseconds), if one was given.
type IsoTime = ([i32; 4], Option<(i32, i32)>);

/// `parse_isoformat_time` over all of `text`.
fn parse_isoformat_time(text: &[u8]) -> Result<IsoTime, IsoError> {
    let end = text.len();
    let mut tz = 0;
    loop {
        if matches!(byte(text, tz), b'Z' | b'+' | b'-') {
            break;
        }
        tz += 1;
        if tz >= end {
            break;
        }
    }
    let (fields, status) = parse_hh_mm_ss_ff(text, 0, tz);
    if status < 0 {
        return Err(IsoError::Invalid);
    }
    if tz == end {
        return if status == 1 {
            Err(IsoError::Invalid)
        } else {
            Ok((fields, None))
        };
    }
    if byte(text, tz) == b'Z' {
        return if byte(text, tz + 1) == 0 {
            Ok((fields, Some((0, 0))))
        } else {
            Err(IsoError::Invalid)
        };
    }
    let sign = if byte(text, tz) == b'-' { -1 } else { 1 };
    let (offset, status) = parse_hh_mm_ss_ff(text, tz + 1, end);
    check_time_fields(offset)?;
    let [hours, minutes, seconds, microseconds] = offset;
    let seconds = sign * (hours * 3600 + minutes * 60 + seconds);
    if status == 0 {
        Ok((fields, Some((seconds, sign * microseconds))))
    } else {
        Err(IsoError::Invalid)
    }
}

/// The UTF-8 encoding of a `str` argument; `None` when it holds a lone surrogate.
fn utf8(text: Gc<string::Str>) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for point in string::code_points(text) {
        let ch = char::from_u32(point)?;
        let mut buffer = [0; 4];
        out.extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
    }
    Some(out)
}

/// The `str` argument of `fromisoformat`, or clinic's `_PyArg_BadArgument` error.
fn iso_argument(rt: &mut Rt, value: Value) -> PyResult<Gc<string::Str>> {
    Gc::<string::Str>::downcast(value).ok_or_else(|| {
        let given = if value.is_none() {
            "None".to_owned()
        } else {
            rt.type_name(value).to_string()
        };
        rt.raise(
            Exc::TypeError,
            format!("fromisoformat() argument must be str, not {given}"),
        )
    })
}

fn iso_error(rt: &mut Rt, value: Value, error: IsoError) -> objects::Raised {
    match error {
        IsoError::Invalid => match repr::repr(rt, value) {
            Ok(shown) => rt.raise(
                Exc::ValueError,
                format!("Invalid isoformat string: {}", text(shown)),
            ),
            Err(raised) => raised,
        },
        IsoError::Range(message) => rt.raise(Exc::ValueError, message),
    }
}

/// `tzinfo_from_isoformat_results`: `None`, `timezone.utc` or a fixed-offset `timezone`.
fn iso_tzinfo(rt: &mut Rt, offset: Option<(i32, i32)>) -> PyResult<Value> {
    let Some((seconds, microseconds)) = offset else {
        return Ok(Value::NONE);
    };
    // SAFETY: builtins native functions run on their enclosing VmThread runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    // `init` registers both before it returns.
    let timezone = vm
        .registered_type(&TIMEZONE_TYPE)
        .expect("_datetime registers timezone");
    let timedelta = vm
        .registered_type(&TIMEDELTA_TYPE)
        .expect("_datetime registers timedelta");
    let timezone = timezone.value(rt);
    let timedelta = timedelta.value(rt);
    if seconds == 0 && microseconds == 0 {
        return attr(rt, timezone, "utc");
    }
    let arguments = [
        Value::int(0).expect("zero"),
        Value::int(i64::from(seconds)).expect("offset seconds"),
        Value::int(i64::from(microseconds)).expect("offset microseconds"),
    ];
    let delta = call::call(rt, timedelta, &arguments, Value::NONE)?;
    call::call(rt, timezone, &[delta], Value::NONE)
}

fn small(value: i32) -> Value {
    Value::int(i64::from(value)).expect("date and time fields are small ints")
}

/// `date.fromisoformat(string)`.
fn date_fromisoformat(rt: &mut Rt, class: Value, value: Value) -> PyResult<Value> {
    let source = iso_argument(rt, value)?;
    let parsed = utf8(source).and_then(|bytes| {
        matches!(bytes.len(), 7 | 8 | 10)
            .then(|| parse_isoformat_date(&bytes, bytes.len()))
            .flatten()
    });
    let Some((year, month, day)) = parsed else {
        return Err(iso_error(rt, value, IsoError::Invalid));
    };
    call::call(
        rt,
        class,
        &[small(year), small(month), small(day)],
        Value::NONE,
    )
}

/// `time.fromisoformat(string)`.
fn time_fromisoformat(rt: &mut Rt, class: Value, value: Value) -> PyResult<Value> {
    let source = iso_argument(rt, value)?;
    let Some(bytes) = utf8(source) else {
        return Err(iso_error(rt, value, IsoError::Invalid));
    };
    let body = if bytes.first() == Some(&b'T') {
        &bytes[1..]
    } else {
        &bytes[..]
    };
    let (mut fields, offset) = match parse_isoformat_time(body) {
        Ok(parsed) => parsed,
        Err(error) => return Err(iso_error(rt, value, error)),
    };
    if fields[0] == 24 {
        if fields[1..] != [0, 0, 0] {
            return Err(rt.raise(Exc::ValueError, MIDNIGHT_ERROR));
        }
        fields[0] = 0;
    }
    let tzinfo = iso_tzinfo(rt, offset)?;
    let [hour, minute, second, microsecond] = fields;
    call::call(
        rt,
        class,
        &[
            small(hour),
            small(minute),
            small(second),
            small(microsecond),
            tzinfo,
        ],
        Value::NONE,
    )
}

/// `_find_isoformat_datetime_separator`: where the date part of `text` ends, if determinable.
fn datetime_separator(text: &[u8]) -> Option<usize> {
    let len = text.len();
    if len == 7 {
        return Some(7);
    }
    if byte(text, 4) == b'-' {
        if byte(text, 5) != b'W' {
            return Some(10);
        }
        if len < 8 {
            return None;
        }
        if len > 8 && byte(text, 8) == b'-' {
            if len == 9 {
                return None;
            }
            if len > 10 && byte(text, 10).is_ascii_digit() {
                return Some(8);
            }
            return Some(10);
        }
        return Some(8);
    }
    if byte(text, 4) != b'W' {
        return Some(8);
    }
    let mut index = 7;
    while index < len && byte(text, index).is_ascii_digit() {
        index += 1;
    }
    if index < 9 {
        Some(index)
    } else if index % 2 == 0 {
        Some(7)
    } else {
        Some(8)
    }
}

/// `datetime.fromisoformat(string)`.
fn datetime_fromisoformat(rt: &mut Rt, class: Value, value: Value) -> PyResult<Value> {
    let source = iso_argument(rt, value)?;
    let mut points: Vec<u32> = string::code_points(source).collect();
    // `_sanitize_isoformat_str`: a surrogate separator at 7, 8 or 10 reads as `T`.
    if points.len() < 7 {
        return Err(iso_error(rt, value, IsoError::Invalid));
    }
    let surrogate = [7, 8, 10]
        .into_iter()
        .take_while(|&at| at <= points.len())
        .find(|&at| points.get(at).is_some_and(|&point| (0xd800..0xe000).contains(&point)));
    if let Some(at) = surrogate {
        points[at] = u32::from(b'T');
    }
    let mut bytes = Vec::with_capacity(points.len());
    for point in points {
        let Some(ch) = char::from_u32(point) else {
            return Err(iso_error(rt, value, IsoError::Invalid));
        };
        let mut buffer = [0; 4];
        bytes.extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
    }
    let Some(separator) = datetime_separator(&bytes) else {
        return Err(iso_error(rt, value, IsoError::Invalid));
    };
    let Some((mut year, mut month, mut day)) = parse_isoformat_date(&bytes, separator) else {
        return Err(iso_error(rt, value, IsoError::Invalid));
    };
    let mut fields = [0; 4];
    let mut offset = None;
    if bytes.len() > separator {
        let lead = bytes[separator];
        let width = if lead & 0x80 == 0 {
            1
        } else {
            match lead & 0xf0 {
                0xe0 => 3,
                0xf0 => 4,
                _ => 2,
            }
        };
        let rest = bytes.get(separator + width..).unwrap_or(&[]);
        match parse_isoformat_time(rest) {
            Ok((parsed, parsed_offset)) => {
                fields = parsed;
                offset = parsed_offset;
            }
            Err(error) => return Err(iso_error(rt, value, error)),
        }
    }
    let tzinfo = iso_tzinfo(rt, offset)?;
    if fields[0] == 24 && (1..=12).contains(&month) {
        let month_days = days_in_month(year, month);
        if day <= month_days {
            if fields[1..] != [0, 0, 0] {
                return Err(rt.raise(Exc::ValueError, MIDNIGHT_ERROR));
            }
            fields[0] = 0;
            day += 1;
            if day > month_days {
                day = 1;
                month += 1;
                if month > 12 {
                    month = 1;
                    year += 1;
                }
            }
        }
    }
    let [hour, minute, second, microsecond] = fields;
    call::call(
        rt,
        class,
        &[
            small(year),
            small(month),
            small(day),
            small(hour),
            small(minute),
            small(second),
            small(microsecond),
            tzinfo,
        ],
        Value::NONE,
    )
}

/// An integer slot (`_year`, `_days`, …) of a `_pydatetime` object.
fn field(rt: &mut Rt, object: Value, name: &'static str) -> PyResult<i64> {
    let value = attr(rt, object, name)?;
    let value = number::index(rt, value)?;
    Ok(int::to_i64(value).unwrap_or(0))
}

/// `timezone.fromutc(dt)`: the C accelerator's `timezone_fromutc`, `dt` plus the fixed
/// offset as `add_datetime_timedelta` computes it (fold 0, built by calling `type(dt)` with
/// the eight fields), instead of `_pydatetime`'s detour through `datetime.__add__`,
/// `timedelta`, `date.fromordinal`, `time` and `datetime.combine`.
fn timezone_fromutc(rt: &mut Rt, this: Value, dt: Value) -> PyResult<Value> {
    // SAFETY: builtins native functions run on their enclosing VmThread runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let datetime = vm
        .registered_type(&DATETIME_TYPE)
        .expect("_datetime registers datetime");
    let class = rt.type_of(dt);
    if !objects::mro::is_subtype(class, datetime) {
        return Err(rt.raise(Exc::TypeError, "fromutc: argument must be a datetime"));
    }
    let tzinfo = attr(rt, dt, "_tzinfo")?;
    if tzinfo != this {
        return Err(rt.raise(Exc::ValueError, "fromutc: dt.tzinfo is not self"));
    }
    let offset = attr(rt, this, "_offset")?;
    let mut microsecond = field(rt, dt, "_microsecond")? + field(rt, offset, "_microseconds")?;
    let mut second = field(rt, dt, "_second")? + field(rt, offset, "_seconds")?;
    let mut minute = field(rt, dt, "_minute")?;
    let mut hour = field(rt, dt, "_hour")?;
    let mut day = field(rt, dt, "_day")? + field(rt, offset, "_days")?;
    let (year, month) = (field(rt, dt, "_year")?, field(rt, dt, "_month")?);
    // `normalize_datetime`: carry each field into the next, then the days into the date.
    second += microsecond.div_euclid(1_000_000);
    microsecond = microsecond.rem_euclid(1_000_000);
    minute += second.div_euclid(60);
    second = second.rem_euclid(60);
    hour += minute.div_euclid(60);
    minute = minute.rem_euclid(60);
    day += hour.div_euclid(24);
    hour = hour.rem_euclid(24);
    // A valid datetime's year and month are in range, so `ymd_to_ord` cannot overflow.
    let ordinal = i64::from(ymd_to_ord(year as i32, month as i32, 1)) + day - 1;
    if !(1..=i64::from(ymd_to_ord(MAXYEAR, 12, 31))).contains(&ordinal) {
        return Err(rt.raise(Exc::OverflowError, "date value out of range"));
    }
    let (year, month, day) = ord_to_ymd(ordinal as i32);
    let fields = [
        small(year),
        small(month),
        small(day),
        small(hour as i32),
        small(minute as i32),
        small(second as i32),
        small(microsecond as i32),
        tzinfo,
    ];
    let class = class.value(rt);
    call::call(rt, class, &fields, Value::NONE)
}

static TIMEZONE_FROMUTC: MethodDef =
    MethodDef::method("fromutc", NativeFn::OneArg(timezone_fromutc))
        .with_doc("fromutc($self, dt, /)\n--\n\ndatetime in UTC -> datetime in local time.");

static DATE_FROMISOFORMAT: MethodDef =
    MethodDef::class_method("fromisoformat", NativeFn::OneArg(date_fromisoformat)).with_doc(
        "fromisoformat($type, string, /)\n--\n\nConstruct a date from a string in ISO 8601 format.",
    );
static TIME_FROMISOFORMAT: MethodDef =
    MethodDef::class_method("fromisoformat", NativeFn::OneArg(time_fromisoformat)).with_doc(
        "fromisoformat($type, string, /)\n--\n\nConstruct a time from a string in ISO 8601 format.",
    );
static DATETIME_FROMISOFORMAT: MethodDef =
    MethodDef::class_method("fromisoformat", NativeFn::OneArg(datetime_fromisoformat)).with_doc(
        "fromisoformat($type, string, /)\n--\n\nConstruct a date from a string in ISO 8601 format.",
    );

/// Creates `_datetime` from `_pydatetime`, installing the C-ordered `datetime.__repr__`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let pure = pure_module(&mut vm.rt)?;
    let module = crate::module::new(vm, "_datetime")?;
    let doc = string::from_str(&mut vm.rt, "Fast implementation of the datetime module.")?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for name in NAMES {
        let value = attr(&mut vm.rt, pure, name)?;
        crate::module::add(vm, module, name, value)?;
    }
    for (name, def) in [
        ("datetime", &DATETIME_REPR),
        ("date", &DATE_FROMISOFORMAT),
        ("time", &TIME_FROMISOFORMAT),
        ("datetime", &DATETIME_FROMISOFORMAT),
        ("timezone", &TIMEZONE_FROMUTC),
    ] {
        let class = attr(&mut vm.rt, pure, name)?;
        let owner = Gc::<Type>::downcast(class).expect("_pydatetime classes are classes");
        // A re-import (`del sys.modules['_datetime']`) finds the classes already patched.
        if owner.has_flags(TypeFlags::IMMUTABLE) {
            continue;
        }
        let wrapper = descr::from_method_def(&mut vm.rt, owner, def)?;
        let key = intern::intern_static(&mut vm.rt, def.name)?;
        attribute::setattr(&mut vm.rt, class, key, wrapper)?;
    }
    // The C accelerator's types are static, hence immutable (`datetime.date.x = 1` raises), and
    // C subclasses such as `zoneinfo.ZoneInfo` may only be immutable over immutable bases.
    for name in ["date", "time", "datetime", "timedelta", "tzinfo", "timezone"] {
        let class = attr(&mut vm.rt, pure, name)?;
        let ty = Gc::<Type>::downcast(class).expect("_pydatetime classes are classes");
        ty.flags.set(ty.flags().union(TypeFlags::IMMUTABLE));
        match name {
            "timezone" => vm.register_type(&TIMEZONE_TYPE, ty),
            "timedelta" => vm.register_type(&TIMEDELTA_TYPE, ty),
            "datetime" => vm.register_type(&DATETIME_TYPE, ty),
            _ => {}
        }
    }
    Ok(module)
}
