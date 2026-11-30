//! The ISO 8601 parsers of `_datetimemodule.c` (`parse_isoformat_date`, `parse_isoformat_time`,
//! `_find_isoformat_datetime_separator`) and the `fromisoformat` class methods built on them:
//! their accepted inputs and error messages are the C module's.

use super::*;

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

/// The UTF-8 encoding of code points; `None` when one is a lone surrogate.
fn utf8(points: impl Iterator<Item = u32>) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for point in points {
        let ch = char::from_u32(point)?;
        let mut buffer = [0; 4];
        out.extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
    }
    Some(out)
}

/// The `str` argument of `fromisoformat`, or clinic's `_PyArg_BadArgument` error.
fn iso_argument(rt: &mut Rt, value: Value) -> PyResult<Gc<string::Str>> {
    Gc::<string::Str>::downcast(value).ok_or_else(|| {
        let message = format!(
            "fromisoformat() argument must be str, not {}",
            clinic::argument_type(rt, value)
        );
        rt.raise(Exc::TypeError, message)
    })
}

/// The `ValueError` of a rejected string.
fn iso_error(rt: &mut Rt, value: Value, error: IsoError) -> objects::Raised {
    match error {
        IsoError::Invalid => match objects::repr::repr(rt, value) {
            Ok(shown) => {
                let shown = Gc::<string::Str>::downcast(shown)
                    .map_or_else(String::new, |text| text.to_string());
                rt.raise(
                    Exc::ValueError,
                    format!("Invalid isoformat string: {shown}"),
                )
            }
            Err(raised) => raised,
        },
        IsoError::Range(message) => rt.raise(Exc::ValueError, message),
    }
}

const MIDNIGHT_ERROR: &str = "minute, second, and microsecond must be 0 when hour is 24";

/// `tzinfo_from_isoformat_results`: `None`, `timezone.utc` or a fixed-offset `timezone`.
fn iso_tzinfo(rt: &mut Rt, offset: Option<(i32, i32)>) -> PyResult<Value> {
    match offset {
        None => Ok(Value::NONE),
        Some((0, 0)) => Ok(utc(rt)),
        Some((seconds, microseconds)) => {
            let delta = new_delta(rt, 0, i64::from(seconds), i64::from(microseconds))?;
            zone::new_timezone(rt, delta, Value::NONE)
        }
    }
}

/// `date.fromisoformat(string)`.
pub(super) fn date_fromisoformat(rt: &mut Rt, class: Value, value: Value) -> PyResult<Value> {
    let source = iso_argument(rt, value)?;
    let parsed = utf8(string::code_points(source)).and_then(|bytes| {
        matches!(bytes.len(), 7 | 8 | 10)
            .then(|| parse_isoformat_date(&bytes, bytes.len()))
            .flatten()
    });
    let Some((year, month, day)) = parsed else {
        return Err(iso_error(rt, value, IsoError::Invalid));
    };
    new_date_subclass(rt, class, year, month, day)
}

/// `time.fromisoformat(string)`.
pub(super) fn time_fromisoformat(rt: &mut Rt, class: Value, value: Value) -> PyResult<Value> {
    let source = iso_argument(rt, value)?;
    let Some(bytes) = utf8(string::code_points(source)) else {
        return Err(iso_error(rt, value, IsoError::Invalid));
    };
    let body = bytes.strip_prefix(b"T").unwrap_or(&bytes);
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
    let [hour, minute, second, us] = fields;
    let clock = Clock {
        hour,
        minute,
        second,
        us,
        fold: 0,
    };
    let time = registered(rt, &TIME_TYPE);
    if Gc::<Type>::downcast(class) == Some(time) {
        return new_time(rt, time, clock, tzinfo);
    }
    let args = [
        small(i64::from(hour)),
        small(i64::from(minute)),
        small(i64::from(second)),
        small(i64::from(us)),
        tzinfo,
    ];
    call::call(rt, class, &args, Value::NONE)
}

/// `datetime.fromisoformat(string)`.
pub(super) fn datetime_fromisoformat(rt: &mut Rt, class: Value, value: Value) -> PyResult<Value> {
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
    let Some(bytes) = utf8(points.into_iter()) else {
        return Err(iso_error(rt, value, IsoError::Invalid));
    };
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
    let [hour, minute, second, us] = fields;
    let clock = Clock {
        hour,
        minute,
        second,
        us,
        fold: 0,
    };
    new_datetime_subclass(rt, class, (year, month, day), clock, tzinfo)
}
