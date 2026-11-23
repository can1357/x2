//! Native `_datetime`: the pure-Python `_pydatetime` types with the C accelerator's behaviour.
//!
//! `datetime.__repr__` prints `fold=1` before `tzinfo=` as CPython's C accelerator does
//! (`_pydatetime` prints them in the other order), and `date`, `time` and
//! `datetime.fromisoformat` run a port of the C accelerator's ISO 8601 parser, so their accepted
//! inputs and error messages are the C module's.
//!
//! The paths behind `email.utils.formatdate` are native too, reading and writing the classes'
//! `__slots__` fields directly as the C accelerator reads its struct fields:
//! `datetime.fromtimestamp` with a tzinfo and `utcfromtimestamp` (naive local time, with its
//! fold detection, and timestamps that are not an int or float in range run `_pydatetime`'s
//! `_fromtimestamp`), `datetime.timetuple`, `datetime.utctimetuple`, `timezone.fromutc` and
//! `timezone.__eq__`. An exact `datetime` result is allocated directly; a subclass is called.
//!
//! The classes come from `_pydatetime`'s source with its private `__slots__` fields renamed
//! (`_year` is stored as `_x2_year`, ...: `capi::datetime_fields`), compiled into a module of
//! their own: CPython's C types keep that state in their struct, so subclasses may define
//! attributes with `_pydatetime`'s field names (pandas' `_Timestamp._year`). `import
//! _pydatetime` is the unchanged pure module, whose classes are not `datetime`'s, as in CPython.

use std::sync::OnceLock;

use abi::Value;
use capi::datetime_fields;
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, RichOp, Rt, Type, TypeFlags, attribute, call, compare,
    descr, instance, int, intern, mro, number, repr, string, structseq, tuple, typeops,
};
use vm::{StateKey, TypeKey, VmThread};

use super::clinic::{self, Signature};
use super::time;

/// Registry identity of `datetime.timezone` (`_pydatetime.timezone`).
pub static TIMEZONE_TYPE: TypeKey = TypeKey::new("_datetime.timezone");
/// Registry identity of `datetime.timedelta` (`_pydatetime.timedelta`).
pub static TIMEDELTA_TYPE: TypeKey = TypeKey::new("_datetime.timedelta");
/// Registry identity of `datetime.datetime` (`_pydatetime.datetime`).
static DATETIME_TYPE: TypeKey = TypeKey::new("_datetime.datetime");
/// Registry identity of `datetime.tzinfo` (`_pydatetime.tzinfo`).
static TZINFO_TYPE: TypeKey = TypeKey::new("_datetime.tzinfo");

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

/// The renamed `_pydatetime` module of this interpreter ([`pure_module`]), kept so a re-import
/// of `_datetime` finds the same classes, as CPython's static types.
static PURE_MODULE: StateKey = StateKey::new("_datetime.pure");

/// `_pydatetime` compiled with its private fields renamed ([`renamed_source`]), run as a module
/// of its own, once per interpreter: the classes of `_datetime`. `import _pydatetime` stays the
/// pure module, as in CPython.
fn pure_module(rt: &mut Rt) -> PyResult<Value> {
    // SAFETY: native functions run on the runtime embedded in their VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let cached = vm.state(&PURE_MODULE);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    let path = vm::import::default_stdlib_path().join("_pydatetime.py");
    let filename = path.to_string_lossy().into_owned();
    let raw = std::fs::read(&path).map_err(|error| {
        vm.rt
            .raise(Exc::ImportError, format!("cannot read {filename}: {error}"))
    })?;
    let text = vm::source::decode(vm, &raw, &filename, frontend::lex::SourceKind::Bytes)?;
    let renamed = match renamed_source(&text) {
        Ok(Renamed {
            text,
            missing: None,
        }) => text,
        Ok(Renamed {
            missing: Some(name),
            ..
        }) => {
            return Err(vm.rt.raise(
                Exc::SystemError,
                format!("{filename} no longer declares the datetime field {name}"),
            ));
        }
        Err(_) => {
            return Err(vm
                .rt
                .raise(Exc::SystemError, format!("cannot tokenize {filename}")));
        }
    };
    let options = vm::source::compile_options(vm);
    let unit = vm::source::compile_text(vm, &renamed, &filename, &options)?;
    let code = vm.load_code(&unit)?;
    let module = crate::module::new(vm, "_pydatetime")?;
    let file = string::from_str(&mut vm.rt, &filename)?;
    crate::module::add(vm, module, "__file__", file)?;
    let builtins = vm.builtins();
    crate::module::add(vm, module, "__builtins__", builtins)?;
    let namespace =
        vm::module::namespace(Gc::<vm::module::Module>::downcast(module).expect("a module"))
            .value(&vm.rt);
    let function = vm::function::new(vm, code, namespace, builtins)?;
    vm::call::run_with_locals(vm, function, namespace)?;
    vm.set_state(&PURE_MODULE, module);
    Ok(module)
}

/// `_pydatetime`'s source after [`renamed_source`].
#[derive(Debug)]
struct Renamed {
    /// The source with the fields renamed.
    text: String,
    /// The first field of [`datetime_fields::RENAMES`] the source never stores, if any.
    missing: Option<&'static str>,
}

/// `_pydatetime`'s source with its private `__slots__` fields renamed to the names of
/// [`datetime_fields::RENAMES`], token by token: each attribute name after a `.` that is a
/// field, and each string literal naming one in a `__slots__ = ...` statement. Comments,
/// other strings and other identifiers are left alone; line numbers do not change.
///
/// CPython's C accelerator keeps these fields in its struct, so a subclass may use any
/// attribute name (pandas' Cython `_Timestamp` has a read-only `_year`), which the Python
/// fields would collide with.
fn renamed_source(source: &str) -> Result<Renamed, frontend::SyntaxError> {
    use frontend::token::TokenKind;
    let tokens = frontend::lex::tokenize(source)?;
    let renamed = |name: &str| {
        datetime_fields::RENAMES
            .iter()
            .position(|&(old, _)| old == name)
    };
    let mut found = [false; datetime_fields::RENAMES.len()];
    let mut text = String::with_capacity(source.len() + source.len() / 16);
    let mut copied = 0;
    let mut slots_statement = false;
    let mut statement_start = true;
    let mut previous = TokenKind::Newline;
    for token in &tokens {
        let spelling = token.span.text(source);
        let replacement = match token.kind {
            TokenKind::Name if previous == TokenKind::Dot => renamed(spelling),
            TokenKind::String if slots_statement => {
                let quote = spelling.chars().next().filter(|&c| c == '\'' || c == '"');
                quote
                    .and_then(|quote| spelling.strip_prefix(quote)?.strip_suffix(quote))
                    .and_then(renamed)
            }
            _ => None,
        };
        if let Some(index) = replacement {
            found[index] = true;
            let (lo, hi) = (token.span.lo as usize, token.span.hi as usize);
            text.push_str(&source[copied..lo]);
            let new = datetime_fields::RENAMES[index].1;
            if token.kind == TokenKind::String {
                let quote = &spelling[..1];
                text.push_str(quote);
                text.push_str(new);
                text.push_str(quote);
            } else {
                text.push_str(new);
            }
            copied = hi;
        }
        match token.kind {
            TokenKind::Newline => {
                slots_statement = false;
                statement_start = true;
            }
            TokenKind::Indent | TokenKind::Dedent => {}
            _ => {
                if statement_start && token.kind == TokenKind::Name && spelling == "__slots__" {
                    slots_statement = true;
                }
                statement_start = false;
            }
        }
        previous = token.kind;
    }
    text.push_str(&source[copied..]);
    let missing = found
        .iter()
        .position(|&seen| !seen)
        .map(|index| datetime_fields::RENAMES[index].0);
    Ok(Renamed { text, missing })
}

/// `datetime.__repr__` with the C accelerator's argument order.
fn datetime_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let mut fields = Vec::with_capacity(7);
    for name in FIELD_NAMES {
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
    let mut result = format!("{}{}({}", prefix, text(qualname), arguments.join(", "));
    let fold = attr(rt, this, datetime_fields::FOLD)?;
    if number::truthy(rt, fold)? {
        result.push_str(", fold=1");
    }
    let tzinfo = attr(rt, this, datetime_fields::TZINFO)?;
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
        .find(|&at| {
            points
                .get(at)
                .is_some_and(|&point| (0xd800..0xe000).contains(&point))
        });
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

/// An integer field (`datetime_fields::DAYS`, …) of a datetime object, read as an attribute.
fn field(rt: &mut Rt, object: Value, name: &'static str) -> PyResult<i64> {
    let value = attr(rt, object, name)?;
    let value = number::index(rt, value)?;
    Ok(int::to_i64(value).unwrap_or(0))
}

/// The names of `datetime`'s date and time slots, in constructor order.
const FIELD_NAMES: [&str; 7] = [
    datetime_fields::YEAR,
    datetime_fields::MONTH,
    datetime_fields::DAY,
    datetime_fields::HOUR,
    datetime_fields::MINUTE,
    datetime_fields::SECOND,
    datetime_fields::MICROSECOND,
];
/// The proleptic Gregorian ordinal of 1970-01-01.
const EPOCH_ORDINAL: i64 = 719_163;
/// The ordinal of 9999-12-31 (`_MAXORDINAL`).
const MAX_ORDINAL: i64 = 3_652_059;
/// The POSIX timestamp of 0001-01-01 00:00:00 UTC.
const MIN_TIMESTAMP: i64 = (1 - EPOCH_ORDINAL) * 86_400;
/// The POSIX timestamp of 9999-12-31 23:59:59 UTC.
const MAX_TIMESTAMP: i64 = (MAX_ORDINAL + 1 - EPOCH_ORDINAL) * 86_400 - 1;
const RANGE_ERROR: &str = "date value out of range";

/// Trailing-field indices of the `_pydatetime` `__slots__` the natives read and write.
struct Slots {
    /// `datetime`'s slots named by [`FIELD_NAMES`].
    datetime: [usize; 7],
    /// `datetime._tzinfo`.
    tzinfo: usize,
    /// `datetime._hashcode`.
    hashcode: usize,
    /// `datetime._fold`.
    fold: usize,
    /// `timedelta._days`, `_seconds` and `_microseconds`.
    timedelta: [usize; 3],
    /// `timezone._offset`.
    offset: usize,
}

/// The slot indices `init` finds; every interpreter's `_pydatetime` declares the same slots.
static SLOTS: OnceLock<Slots> = OnceLock::new();

/// The slot indices; `init` has found them.
fn slots() -> &'static Slots {
    SLOTS.get().expect("_datetime finds the slot indices")
}

/// The field index of the `__slots__` member `name` of `class`.
fn member_index(rt: &mut Rt, class: Value, name: &'static str) -> PyResult<usize> {
    let member = attr(rt, class, name)?;
    let (_, index) =
        descr::member_field(member).expect("_pydatetime declares its fields in __slots__");
    Ok(usize::from(index))
}

/// Reads the slot indices off the `_pydatetime` classes' member descriptors.
fn find_slots(rt: &mut Rt, pure: Value) -> PyResult<Slots> {
    let datetime = attr(rt, pure, "datetime")?;
    let timedelta = attr(rt, pure, "timedelta")?;
    let timezone = attr(rt, pure, "timezone")?;
    let mut fields = [0; 7];
    for (index, name) in fields.iter_mut().zip(FIELD_NAMES) {
        *index = member_index(rt, datetime, name)?;
    }
    let mut delta = [0; 3];
    for (index, name) in delta.iter_mut().zip([
        datetime_fields::DAYS,
        datetime_fields::SECONDS,
        datetime_fields::MICROSECONDS,
    ]) {
        *index = member_index(rt, timedelta, name)?;
    }
    Ok(Slots {
        datetime: fields,
        tzinfo: member_index(rt, datetime, datetime_fields::TZINFO)?,
        hashcode: member_index(rt, datetime, datetime_fields::HASHCODE)?,
        fold: member_index(rt, datetime, datetime_fields::FOLD)?,
        timedelta: delta,
        offset: member_index(rt, timezone, datetime_fields::OFFSET)?,
    })
}

/// The registered `_pydatetime` classes.
struct Types {
    datetime: Gc<Type>,
    timedelta: Gc<Type>,
    timezone: Gc<Type>,
    tzinfo: Gc<Type>,
}

fn types(rt: &mut Rt) -> Types {
    // SAFETY: builtins native functions run on their enclosing VmThread runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let registered = |key: &'static TypeKey| {
        vm.registered_type(key)
            .expect("_datetime registers its classes")
    };
    Types {
        datetime: registered(&DATETIME_TYPE),
        timedelta: registered(&TIMEDELTA_TYPE),
        timezone: registered(&TIMEZONE_TYPE),
        tzinfo: registered(&TZINFO_TYPE),
    }
}

/// Slot `index` of `object`, or its attribute `name` when the slot is unset (which raises
/// the `AttributeError` the Python attribute access raises).
fn slot_value(rt: &mut Rt, object: Value, index: usize, name: &'static str) -> PyResult<Value> {
    let value = rt
        .fields(object)
        .filter(|fields| index < fields.len())
        .map_or(Value::UNBOUND, |fields| fields.get(index));
    if value.is_unbound() {
        attr(rt, object, name)
    } else {
        Ok(value)
    }
}

/// `operator.index` of each of `values` into `fields`, `None` for ints beyond `i32` (outside
/// every field's range).
fn index_fields(rt: &mut Rt, values: &mut [Value], fields: &mut [Option<i32>]) -> PyResult<()> {
    for (value, field) in values.iter_mut().zip(fields) {
        if !value.is_int() {
            *value = number::index(rt, *value)?;
        }
        *field = int::to_i64(*value).and_then(|value| i32::try_from(value).ok());
    }
    Ok(())
}

/// True when the indexed field is in `low..=high`.
fn within(field: Option<i32>, low: i32, high: i32) -> bool {
    field.is_some_and(|field| (low..=high).contains(&field))
}

/// `str(value)` of an indexed field, for range messages.
fn shown(rt: &mut Rt, value: Value) -> PyResult<String> {
    Ok(text(repr::to_str(rt, value)?))
}

/// `_check_date_fields` then `_check_time_fields` (without `fold`): the seven fields as ints,
/// or their `TypeError` or range `ValueError`.
fn check_fields(rt: &mut Rt, mut values: [Value; 7]) -> PyResult<[i32; 7]> {
    let mut fields = [None; 7];
    index_fields(rt, &mut values[..3], &mut fields[..3])?;
    if !within(fields[0], MINYEAR, MAXYEAR) {
        let year = shown(rt, values[0])?;
        return Err(rt.raise(
            Exc::ValueError,
            format!("year must be in {MINYEAR}..{MAXYEAR}, not {year}"),
        ));
    }
    if !within(fields[1], 1, 12) {
        let month = shown(rt, values[1])?;
        return Err(rt.raise(
            Exc::ValueError,
            format!("month must be in 1..12, not {month}"),
        ));
    }
    let (year, month) = (fields[0].unwrap_or(MINYEAR), fields[1].unwrap_or(1));
    let month_days = days_in_month(year, month);
    if !within(fields[2], 1, month_days) {
        let day = shown(rt, values[2])?;
        return Err(rt.raise(
            Exc::ValueError,
            format!("day {day} must be in range 1..{month_days} for month {month} in year {year}"),
        ));
    }
    index_fields(rt, &mut values[3..], &mut fields[3..])?;
    for (at, name, high) in [
        (3, "hour", 23),
        (4, "minute", 59),
        (5, "second", 59),
        (6, "microsecond", 999_999),
    ] {
        if !within(fields[at], 0, high) {
            let value = shown(rt, values[at])?;
            return Err(rt.raise(
                Exc::ValueError,
                format!("{name} must be in 0..{high}, not {value}"),
            ));
        }
    }
    Ok(fields.map(|field| field.unwrap_or(0)))
}

/// The date and time fields and the tzinfo of `dt`, an instance of a `datetime` subtype, read
/// from its slots as the C accelerator reads them (overridden properties are not consulted).
fn datetime_state(rt: &mut Rt, dt: Value) -> PyResult<([i32; 7], Value)> {
    let slots = slots();
    let storage = rt.fields(dt);
    let read = |index: usize| {
        storage
            .filter(|fields| index < fields.len())
            .map_or(Value::UNBOUND, |fields| fields.get(index))
    };
    let mut values = [Value::UNBOUND; 7];
    for ((value, index), name) in values.iter_mut().zip(slots.datetime).zip(FIELD_NAMES) {
        *value = read(index);
        if value.is_unbound() {
            *value = attr(rt, dt, name)?;
        }
    }
    let mut tzinfo = read(slots.tzinfo);
    if tzinfo.is_unbound() {
        tzinfo = attr(rt, dt, datetime_fields::TZINFO)?;
    }
    Ok((check_fields(rt, values)?, tzinfo))
}

/// A new exact `datetime` of checked `fields`, `tzinfo` and fold 0: what `datetime.__new__`
/// builds, without running it.
fn new_datetime(rt: &mut Rt, class: Gc<Type>, fields: [i32; 7], tzinfo: Value) -> PyResult<Value> {
    let slots = slots();
    let object = instance::new(rt, class)?;
    let storage = rt.fields(object).expect("datetime instances have fields");
    for (value, index) in fields.into_iter().zip(slots.datetime) {
        storage.set(rt, index, small(value));
    }
    storage.set(rt, slots.tzinfo, tzinfo);
    storage.set(rt, slots.hashcode, small(-1));
    storage.set(rt, slots.fold, small(0));
    Ok(object)
}

/// `class(*fields, tzinfo)`: built directly for the exact `datetime`, by calling `class`
/// otherwise (a subclass may override construction).
fn construct(
    rt: &mut Rt,
    types: &Types,
    class: Value,
    fields: [i32; 7],
    tzinfo: Value,
) -> PyResult<Value> {
    if Gc::<Type>::downcast(class) == Some(types.datetime) {
        return new_datetime(rt, types.datetime, fields, tzinfo);
    }
    let [year, month, day, hour, minute, second, microsecond] = fields.map(small);
    let arguments = [year, month, day, hour, minute, second, microsecond, tzinfo];
    call::call(rt, class, &arguments, Value::NONE)
}

/// The days, seconds and microseconds of the `timedelta` `delta`.
fn delta_parts(rt: &mut Rt, types: &Types, delta: Value) -> PyResult<[i64; 3]> {
    if rt.type_of(delta) == types.timedelta
        && let Some(storage) = rt.fields(delta)
    {
        let parts = slots().timedelta.map(|index| storage.get(index));
        if parts.iter().all(|part| part.is_int()) {
            return Ok(parts.map(Value::as_int));
        }
    }
    Ok([
        field(rt, delta, datetime_fields::DAYS)?,
        field(rt, delta, datetime_fields::SECONDS)?,
        field(rt, delta, datetime_fields::MICROSECONDS)?,
    ])
}

/// The days, seconds and microseconds of the offset of `zone`, a `timezone`.
fn zone_offset(rt: &mut Rt, types: &Types, zone: Value) -> PyResult<[i64; 3]> {
    let offset = slot_value(rt, zone, slots().offset, datetime_fields::OFFSET)?;
    delta_parts(rt, types, offset)
}

/// `fields` plus `sign` times the duration `delta` (days, seconds, microseconds), carried into
/// range as the C accelerator's `normalize_datetime` does; `None` outside years 1..=9999.
fn shift(fields: [i32; 7], delta: [i64; 3], sign: i128) -> Option<[i32; 7]> {
    let [year, month, day, hour, minute, second, microsecond] = fields.map(i128::from);
    let [days, seconds, microseconds] = delta.map(i128::from);
    let microsecond = microsecond + sign * microseconds;
    let second = second + sign * seconds + microsecond.div_euclid(1_000_000);
    let minute = minute + second.div_euclid(60);
    let hour = hour + minute.div_euclid(60);
    let day = day + sign * days + hour.div_euclid(24);
    // Checked fields keep the year and month in range, so `ymd_to_ord` cannot overflow.
    let ordinal = i128::from(ymd_to_ord(year as i32, month as i32, 1)) + day - 1;
    if !(1..=i128::from(MAX_ORDINAL)).contains(&ordinal) {
        return None;
    }
    let (year, month, day) = ord_to_ymd(ordinal as i32);
    Some([
        year,
        month,
        day,
        hour.rem_euclid(24) as i32,
        minute.rem_euclid(60) as i32,
        second.rem_euclid(60) as i32,
        microsecond.rem_euclid(1_000_000) as i32,
    ])
}

/// `_fromtimestamp`'s split of `timestamp` into whole seconds and microseconds (`math.modf`,
/// then `round`: half to even) for an exact int or float whose UTC date is in years
/// 1..=9999; `None` for anything else.
fn split_timestamp(timestamp: Value) -> Option<(i64, i32)> {
    let (seconds, microsecond) = if timestamp.is_int() {
        (timestamp.as_int(), 0)
    } else if timestamp.is_float() {
        let value = timestamp.as_f64();
        let mut seconds = value.trunc();
        let mut microsecond = ((value - seconds) * 1e6).round_ties_even();
        if microsecond >= 1e6 {
            seconds += 1.0;
            microsecond -= 1e6;
        } else if microsecond < 0.0 {
            seconds -= 1.0;
            microsecond += 1e6;
        }
        // Also false for infinities and NaN.
        if !(MIN_TIMESTAMP as f64..=MAX_TIMESTAMP as f64).contains(&seconds) {
            return None;
        }
        (seconds as i64, microsecond as i32)
    } else {
        return None;
    };
    (MIN_TIMESTAMP..=MAX_TIMESTAMP)
        .contains(&seconds)
        .then_some((seconds, microsecond))
}

/// The UTC date and time `seconds` after the epoch (`time.gmtime`), with `microsecond`.
const fn utc_fields(seconds: i64, microsecond: i32) -> [i32; 7] {
    let days = seconds.div_euclid(86_400);
    let of_day = seconds.rem_euclid(86_400) as i32;
    let (year, month, day) = ord_to_ymd((days + EPOCH_ORDINAL) as i32);
    [
        year,
        month,
        day,
        of_day / 3600,
        of_day / 60 % 60,
        of_day % 60,
        microsecond,
    ]
}

/// The C accelerator's `ValueError` for a NaN timestamp (`_PyTime_ObjectToTimeval`).
fn check_nan(rt: &mut Rt, timestamp: Value) -> PyResult<()> {
    if timestamp.is_float() && timestamp.as_f64().is_nan() {
        return Err(rt.raise(Exc::ValueError, "Invalid value NaN (not a number)"));
    }
    Ok(())
}

/// `class._fromtimestamp(timestamp, utc, tz)`: `_pydatetime`'s implementation.
fn python_fromtimestamp(
    rt: &mut Rt,
    class: Value,
    timestamp: Value,
    utc: bool,
    tz: Value,
) -> PyResult<Value> {
    let method = attr(rt, class, "_fromtimestamp")?;
    call::call(
        rt,
        method,
        &[timestamp, Value::from_bool(utc), tz],
        Value::NONE,
    )
}

/// `class._fromtimestamp(timestamp, True, tz)`: the UTC fields built natively when the
/// timestamp is an int or float in range, then `tz.fromutc` (folded into building the result
/// for the exact `datetime` and a `timezone`); `_pydatetime`'s implementation otherwise.
fn from_utc_timestamp(
    rt: &mut Rt,
    types: &Types,
    class: Value,
    timestamp: Value,
    tz: Value,
) -> PyResult<Value> {
    let Some((seconds, microsecond)) = split_timestamp(timestamp) else {
        return python_fromtimestamp(rt, class, timestamp, true, tz);
    };
    let fields = utc_fields(seconds, microsecond);
    if Gc::<Type>::downcast(class) == Some(types.datetime)
        && !tz.is_none()
        && rt.type_of(tz) == types.timezone
    {
        let offset = zone_offset(rt, types, tz)?;
        let Some(local) = shift(fields, offset, 1) else {
            return Err(rt.raise(Exc::OverflowError, RANGE_ERROR));
        };
        return new_datetime(rt, types.datetime, local, tz);
    }
    let result = construct(rt, types, class, fields, tz)?;
    if tz.is_none() {
        return Ok(result);
    }
    let fromutc = attr(rt, tz, "fromutc")?;
    call::call(rt, fromutc, &[result], Value::NONE)
}

static FROMTIMESTAMP_SIGNATURE: Signature = Signature {
    name: "fromtimestamp",
    qualified: "datetime.fromtimestamp",
    params: &["timestamp", "tz"],
    positional_only: 0,
    positional: 2,
    required: 1,
};

/// `datetime.fromtimestamp(timestamp, tz=None)`: built natively for an aware result
/// ([`from_utc_timestamp`]); naive local time, with its fold detection, runs `_pydatetime`'s
/// `_fromtimestamp`.
fn datetime_fromtimestamp(
    rt: &mut Rt,
    class: Value,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    let params = FROMTIMESTAMP_SIGNATURE.params;
    // Argument Clinic counts keywords too before it looks at their names.
    if args.len() > params.len() {
        let message = format!(
            "fromtimestamp() takes at most {} arguments ({} given)",
            params.len(),
            args.len()
        );
        return Err(rt.raise(Exc::TypeError, message));
    }
    if let Some(names) = Gc::<tuple::Tuple>::downcast(names) {
        // Argument Clinic's unknown-keyword message, with its spelling suggestion.
        for index in 0..tuple::len(names) {
            let keyword = tuple::item(names, index);
            if !params
                .iter()
                .any(|&param| crate::module::name_is(keyword, param))
            {
                let keyword = text(keyword);
                let hint = vm::call::suggestion(&keyword, params)
                    .map_or_else(String::new, |close| format!(". Did you mean '{close}'?"));
                let message =
                    format!("fromtimestamp() got an unexpected keyword argument '{keyword}'{hint}");
                return Err(rt.raise(Exc::TypeError, message));
            }
        }
    }
    let [timestamp, tz] = clinic::bind(rt, &FROMTIMESTAMP_SIGNATURE, args, names)?;
    let tz = if tz.is_missing() { Value::NONE } else { tz };
    let types = types(rt);
    if !tz.is_none() && rt.type_of(tz) != types.timezone {
        let tzinfo = types.tzinfo.value(rt);
        if !typeops::isinstance(rt, tz, tzinfo)? {
            let message = format!(
                "tzinfo argument must be None or of a tzinfo subclass, not type '{}'",
                rt.type_name(tz)
            );
            return Err(rt.raise(Exc::TypeError, message));
        }
    }
    check_nan(rt, timestamp)?;
    if tz.is_none() {
        return python_fromtimestamp(rt, class, timestamp, false, tz);
    }
    from_utc_timestamp(rt, &types, class, timestamp, tz)
}

/// `datetime.utcfromtimestamp(timestamp)`: the deprecation warning, then
/// [`from_utc_timestamp`] without a tzinfo.
fn datetime_utcfromtimestamp(rt: &mut Rt, class: Value, timestamp: Value) -> PyResult<Value> {
    rt.warn(
        Exc::DeprecationWarning,
        "datetime.datetime.utcfromtimestamp() is deprecated and scheduled for removal in a \
         future version. Use timezone-aware objects to represent datetimes in UTC: \
         datetime.datetime.fromtimestamp(timestamp, datetime.UTC).",
        1,
    )?;
    check_nan(rt, timestamp)?;
    let types = types(rt);
    from_utc_timestamp(rt, &types, class, timestamp, Value::NONE)
}

/// `_build_struct_time`: the `time.struct_time` of the date and time in `fields` with
/// `tm_isdst` `dst`.
fn struct_time(rt: &mut Rt, fields: [i32; 7], dst: i32) -> PyResult<Value> {
    let [year, month, day, hour, minute, second, _] = fields;
    let weekday = (ymd_to_ord(year, month, day) + 6) % 7;
    let yday = DAYS_BEFORE_MONTH[month as usize] + i32::from(month > 2 && is_leap(year)) + day;
    // SAFETY: builtins native functions run on their enclosing VmThread runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let ty = vm
        .registered_type(&time::STRUCT_TIME)
        .expect("_pydatetime imports time");
    let values = [year, month, day, hour, minute, second, weekday, yday, dst].map(small);
    structseq::new(rt, ty, &values)
}

/// `datetime.timetuple()`: the fields as the C accelerator reads them, `tm_isdst` from
/// `datetime.dst(self)` (-1 without a tzinfo or for a `timezone`, whose `dst` is `None`).
fn datetime_timetuple(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let types = types(rt);
    let (fields, tzinfo) = datetime_state(rt, this)?;
    let dst = if tzinfo.is_none() || rt.type_of(tzinfo) == types.timezone {
        -1
    } else {
        let class = types.datetime.value(rt);
        let method = attr(rt, class, "dst")?;
        let dst = call::call(rt, method, &[this], Value::NONE)?;
        if dst.is_none() {
            -1
        } else {
            i32::from(number::truthy(rt, dst)?)
        }
    };
    struct_time(rt, fields, dst)
}

/// `datetime.utctimetuple()`: the fields less `datetime.utcoffset(self)` (a `timezone`'s
/// offset read directly), `tm_isdst` 0.
fn datetime_utctimetuple(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let types = types(rt);
    let (mut fields, tzinfo) = datetime_state(rt, this)?;
    let offset = if tzinfo.is_none() {
        None
    } else if rt.type_of(tzinfo) == types.timezone {
        Some(zone_offset(rt, &types, tzinfo)?)
    } else {
        let class = types.datetime.value(rt);
        let method = attr(rt, class, "utcoffset")?;
        let offset = call::call(rt, method, &[this], Value::NONE)?;
        if offset.is_none() {
            None
        } else {
            Some(delta_parts(rt, &types, offset)?)
        }
    };
    if let Some(offset) = offset {
        let Some(utc) = shift(fields, offset, -1) else {
            return Err(rt.raise(Exc::OverflowError, RANGE_ERROR));
        };
        fields = utc;
    }
    struct_time(rt, fields, 0)
}

/// `timezone.__eq__`: equal offsets; `NotImplemented` against anything but a `timezone`.
fn timezone_eq(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let types = types(rt);
    let theirs = if rt.type_of(other) == types.timezone {
        slot_value(rt, other, slots().offset, datetime_fields::OFFSET)?
    } else {
        let class = types.timezone.value(rt);
        if !typeops::isinstance(rt, other, class)? {
            return Ok(Value::NOT_IMPLEMENTED);
        }
        attr(rt, other, datetime_fields::OFFSET)?
    };
    let mine = slot_value(rt, this, slots().offset, datetime_fields::OFFSET)?;
    if rt.type_of(mine) == types.timedelta && rt.type_of(theirs) == types.timedelta {
        let equal = delta_parts(rt, &types, mine)? == delta_parts(rt, &types, theirs)?;
        return Ok(Value::from_bool(equal));
    }
    compare::rich_compare(rt, mine, theirs, RichOp::Eq)
}

/// `timezone.fromutc(dt)`: the C accelerator's `timezone_fromutc`, `dt` plus the fixed
/// offset as `add_datetime_timedelta` computes it (fold 0, built as `type(dt)` with the eight
/// fields builds it), instead of `_pydatetime`'s detour through `datetime.__add__`,
/// `timedelta`, `date.fromordinal`, `time` and `datetime.combine`.
fn timezone_fromutc(rt: &mut Rt, this: Value, dt: Value) -> PyResult<Value> {
    let types = types(rt);
    let class = rt.type_of(dt);
    if !mro::is_subtype(class, types.datetime) {
        return Err(rt.raise(Exc::TypeError, "fromutc: argument must be a datetime"));
    }
    let tzinfo = slot_value(rt, dt, slots().tzinfo, datetime_fields::TZINFO)?;
    if tzinfo != this {
        return Err(rt.raise(Exc::ValueError, "fromutc: dt.tzinfo is not self"));
    }
    let (fields, _) = datetime_state(rt, dt)?;
    let offset = zone_offset(rt, &types, this)?;
    let Some(local) = shift(fields, offset, 1) else {
        return Err(rt.raise(Exc::OverflowError, RANGE_ERROR));
    };
    let class = class.value(rt);
    construct(rt, &types, class, local, tzinfo)
}

static TIMEZONE_FROMUTC: MethodDef =
    MethodDef::method("fromutc", NativeFn::OneArg(timezone_fromutc))
        .with_doc("fromutc($self, dt, /)\n--\n\ndatetime in UTC -> datetime in local time.");
static TIMEZONE_EQ: MethodDef =
    MethodDef::method("__eq__", NativeFn::OneArg(timezone_eq)).with_doc("Return self==value.");
static DATETIME_FROMTIMESTAMP: MethodDef =
    MethodDef::class_method("fromtimestamp", NativeFn::Keywords(datetime_fromtimestamp)).with_doc(
        "fromtimestamp($type, /, timestamp, tz=None)\n--\n\nCreate a datetime from a POSIX \
             timestamp.\n\nThe timestamp is a number, e.g. created via time.time(), that \
             is\ninterpreted as local time.",
    );
static DATETIME_UTCFROMTIMESTAMP: MethodDef = MethodDef::class_method(
    "utcfromtimestamp",
    NativeFn::OneArg(datetime_utcfromtimestamp),
)
.with_doc(
    "utcfromtimestamp($type, timestamp, /)\n--\n\nCreate a naive UTC datetime from a \
             POSIX timestamp.",
);
static DATETIME_TIMETUPLE: MethodDef =
    MethodDef::method("timetuple", NativeFn::NoArgs(datetime_timetuple)).with_doc(
        "timetuple($self, /)\n--\n\nReturn time tuple, compatible with time.localtime().",
    );
static DATETIME_UTCTIMETUPLE: MethodDef =
    MethodDef::method("utctimetuple", NativeFn::NoArgs(datetime_utctimetuple)).with_doc(
        "utctimetuple($self, /)\n--\n\nReturn UTC time tuple, compatible with \
         time.localtime().",
    );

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

/// Creates `_datetime` from `_pydatetime`, installing the native methods.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let pure = pure_module(&mut vm.rt)?;
    if SLOTS.get().is_none() {
        let slots = find_slots(&mut vm.rt, pure)?;
        let _ = SLOTS.set(slots);
    }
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
        ("timezone", &TIMEZONE_EQ),
        ("datetime", &DATETIME_FROMTIMESTAMP),
        ("datetime", &DATETIME_UTCFROMTIMESTAMP),
        ("datetime", &DATETIME_TIMETUPLE),
        ("datetime", &DATETIME_UTCTIMETUPLE),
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
    for name in [
        "date",
        "time",
        "datetime",
        "timedelta",
        "tzinfo",
        "timezone",
    ] {
        let class = attr(&mut vm.rt, pure, name)?;
        let ty = Gc::<Type>::downcast(class).expect("_pydatetime classes are classes");
        ty.flags.set(ty.flags().union(TypeFlags::IMMUTABLE));
        match name {
            "timezone" => vm.register_type(&TIMEZONE_TYPE, ty),
            "timedelta" => vm.register_type(&TIMEDELTA_TYPE, ty),
            "datetime" => vm.register_type(&DATETIME_TYPE, ty),
            "tzinfo" => vm.register_type(&TZINFO_TYPE, ty),
            _ => {}
        }
    }
    Ok(module)
}

#[cfg(test)]
mod tests {
    use frontend::token::TokenKind;

    use super::{datetime_fields, renamed_source};

    /// The pinned `_pydatetime.py` still stores every field of the table, and no attribute or
    /// string token of the old names survives the rename (an upgraded standard library that
    /// renamed or added a field fails here).
    #[test]
    fn every_pydatetime_field_is_renamed() {
        let path = vm::import::default_stdlib_path().join("_pydatetime.py");
        let source = std::fs::read_to_string(&path).expect("the standard library's _pydatetime.py");
        let renamed = renamed_source(&source).expect("_pydatetime.py tokenizes");
        assert_eq!(
            renamed.missing, None,
            "a field of the table is not in _pydatetime.py"
        );
        assert_eq!(renamed.text.lines().count(), source.lines().count());
        let tokens = frontend::lex::tokenize(&renamed.text).expect("the renamed source tokenizes");
        let old = |text: &str| {
            datetime_fields::RENAMES
                .iter()
                .any(|&(name, _)| name == text)
        };
        for token in tokens {
            let spelling = token.span.text(&renamed.text);
            match token.kind {
                TokenKind::Name => assert!(!old(spelling), "{spelling} left in _pydatetime"),
                TokenKind::String => {
                    let inner = spelling
                        .get(1..spelling.len().saturating_sub(1))
                        .unwrap_or("");
                    assert!(!old(inner), "{spelling} left in _pydatetime");
                }
                _ => {}
            }
        }
    }
}
