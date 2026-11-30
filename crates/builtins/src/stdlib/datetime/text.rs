//! Text helpers shared by the types: `wrap_strftime`, `format_utcoffset`, `format_ctime` and
//! `build_struct_time` of `_datetimemodule.c`.

use std::sync::LazyLock;

use super::*;

/// `format_ctime`: `Sat Jan  1 00:00:00 2000`.
pub(super) fn ctime(rt: &mut Rt, (year, month, day): (i32, i32, i32), clock: Clock) -> PyResult<Value> {
    const DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let text = format!(
        "{} {} {day:2} {:02}:{:02}:{:02} {year:04}",
        DAYS[weekday(year, month, day) as usize],
        MONTHS[month as usize - 1],
        clock.hour,
        clock.minute,
        clock.second
    );
    string::from_str(rt, &text)
}

/// `format_utcoffset`: `tzinfo.utcoffset(arg)` as `±HH<sep>MM[<sep>SS[.ffffff]]`, empty for
/// `None`.
pub(super) fn utcoffset_text(rt: &mut Rt, sep: &str, tzinfo: Value, arg: Value) -> PyResult<String> {
    let offset = zone::call_offset(rt, tzinfo, arg, false)?;
    if offset.is_none() {
        return Ok(String::new());
    }
    Ok(zone::offset_text(read_delta(rt, offset), sep))
}

/// `build_struct_time`: `time.struct_time((y, m, d, hh, mm, ss, weekday, yday, dst))`.
pub(super) fn struct_time(
    rt: &mut Rt,
    (year, month, day): (i32, i32, i32),
    clock: Clock,
    dst: i32,
) -> PyResult<Value> {
    let class = module_attr(rt, "time", "struct_time")?;
    let fields = [
        year,
        month,
        day,
        clock.hour,
        clock.minute,
        clock.second,
        weekday(year, month, day),
        days_before_month(year, month) + day,
        dst,
    ]
    .map(|field| small(i64::from(field)));
    let fields = tuple::from_slice(rt, &fields)?;
    call::call(rt, class, &[fields], Value::NONE)
}

/// `normalize_century`: whether the platform's `%Y` leaves years below 1000 unpadded.
fn normalize_century() -> bool {
    static CACHE: LazyLock<bool> = LazyLock::new(|| {
        // SAFETY: a zeroed `tm` is a valid broken-down time; the buffer outlives the call and
        // its length is passed.
        unsafe {
            let mut date: libc::tm = core::mem::zeroed();
            date.tm_year = -1801;
            date.tm_mday = 1;
            let mut year = [0u8; 5];
            let written =
                libc::strftime(year.as_mut_ptr().cast(), year.len(), c"%Y".as_ptr(), &date);
            written != 0 && &year[..written] != b"0099"
        }
    });
    *CACHE
}

/// The tzinfo of a `time` or `datetime` (`get_tzinfo_member`); `None` for a `date`.
fn tzinfo_member(rt: &Rt, object: Value) -> Value {
    if is_a(rt, object, &DATETIME_TYPE) {
        datetime_tzinfo(rt, object)
    } else if is_a(rt, object, &TIME_TYPE) {
        time_tzinfo(rt, object)
    } else {
        Value::NONE
    }
}

/// `make_somezreplacement`: the `%z` (`sep` empty) or `%:z` text.
fn z_replacement(rt: &mut Rt, object: Value, sep: &str, arg: Value) -> PyResult<Vec<u32>> {
    let tzinfo = tzinfo_member(rt, object);
    if tzinfo.is_none() {
        return Ok(Vec::new());
    }
    let text = utcoffset_text(rt, sep, tzinfo, arg)?;
    Ok(text.chars().map(u32::from).collect())
}

/// `make_Zreplacement`: the tzname with `%` doubled, through `str.replace`.
fn tzname_replacement(rt: &mut Rt, object: Value, arg: Value) -> PyResult<Vec<u32>> {
    let tzinfo = tzinfo_member(rt, object);
    if tzinfo.is_none() {
        return Ok(Vec::new());
    }
    let name = zone::call_tzname(rt, tzinfo, arg)?;
    if name.is_none() {
        return Ok(Vec::new());
    }
    let percent = string::from_str(rt, "%")?;
    let doubled = string::from_str(rt, "%%")?;
    let replaced = call_method(rt, name, "replace", &[percent, doubled])?;
    let Some(replaced) = Gc::<string::Str>::downcast(replaced) else {
        return Err(rt.raise(Exc::TypeError, "tzname.replace() did not return a string"));
    };
    Ok(string::code_points(replaced).collect())
}

/// The microsecond of a `time` or `datetime`, 0 for a `date` (`make_freplacement`).
fn microsecond(rt: &Rt, object: Value) -> i32 {
    if is_a(rt, object, &TIME_TYPE) {
        read_time_clock(rt, object).us
    } else if is_a(rt, object, &DATETIME_TYPE) {
        read_datetime_clock(rt, object).us
    } else {
        0
    }
}

/// `wrap_strftime`: replaces `%z`, `%:z`, `%Z`, `%f` (and pads `%Y`, `%G`, `%F`, `%C` below
/// year 1000 where the platform does not) before calling `time.strftime(format, timetuple)`.
pub(super) fn strftime(
    rt: &mut Rt,
    object: Value,
    format: Value,
    timetuple: Value,
    arg: Value,
) -> PyResult<Value> {
    let strftime = module_attr(rt, "time", "strftime")?;
    let source = Gc::<string::Str>::downcast(format).expect("the format is a str");
    let points: Vec<u32> = string::code_points(source).collect();
    let mut out: Vec<u32> = Vec::new();
    let (mut zreplacement, mut colon_z, mut name, mut fraction) = (None, None, None, None);
    let mut start = 0;
    let mut index = 0;
    let percent = u32::from('%');
    while index < points.len() {
        if points[index] != percent {
            index += 1;
            continue;
        }
        let end = index;
        index += 1;
        let Some(&ch) = points.get(index) else {
            break;
        };
        index += 1;
        let replacement: &Vec<u32> = match char::from_u32(ch) {
            Some('z') => {
                if zreplacement.is_none() {
                    zreplacement = Some(z_replacement(rt, object, "", arg)?);
                }
                zreplacement.as_ref().expect("computed")
            }
            Some(':') if points.get(index) == Some(&u32::from('z')) => {
                index += 1;
                if colon_z.is_none() {
                    colon_z = Some(z_replacement(rt, object, ":", arg)?);
                }
                colon_z.as_ref().expect("computed")
            }
            Some('Z') => {
                if name.is_none() {
                    name = Some(tzname_replacement(rt, object, arg)?);
                }
                name.as_ref().expect("computed")
            }
            Some('f') => {
                if fraction.is_none() {
                    let text = format!("{:06}", microsecond(rt, object));
                    fraction = Some(text.chars().map(u32::from).collect());
                }
                fraction.as_ref().expect("computed")
            }
            Some(code @ ('Y' | 'G' | 'F' | 'C')) if normalize_century() => {
                let item = objects::container::getitem(rt, timetuple, small(0))?;
                let mut year = long_value(rt, item)?;
                if year >= 1000 {
                    continue;
                }
                if code == 'G' {
                    let spec = string::from_str(rt, "%G")?;
                    let text = call::call(rt, strftime, &[spec, timetuple], Value::NONE)?;
                    let number = number::to_int(rt, text)?;
                    year = long_value(rt, number)?;
                }
                let mut text = if code == 'F' {
                    format!("{year:04}-%m-%d")
                } else {
                    format!("{year:04}")
                };
                if code == 'C' {
                    text.truncate(text.len() - 2);
                }
                out.extend_from_slice(&points[start..end]);
                out.extend(text.chars().map(u32::from));
                start = index;
                continue;
            }
            _ => continue,
        };
        out.extend_from_slice(&points[start..end]);
        out.extend_from_slice(replacement);
        start = index;
    }
    let format = if start == 0 {
        format
    } else {
        out.extend_from_slice(&points[start..]);
        string::from_code_points(rt, &out)?
    };
    call::call(rt, strftime, &[format, timetuple], Value::NONE)
}

/// `PyLong_AsLong` of an int.
fn long_value(rt: &mut Rt, value: Value) -> PyResult<i64> {
    let value = number::index(rt, value)?;
    int::to_i64(value).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C long",
        )
    })
}

/// `date.__format__` / `time.__format__`: `str(self)` for an empty spec, else
/// `self.strftime(spec)`.
pub(super) fn format(rt: &mut Rt, this: Value, spec: Value) -> PyResult<Value> {
    let Some(text) = Gc::<string::Str>::downcast(spec) else {
        let message = format!(
            "__format__() argument must be str, not {}",
            clinic::argument_type(rt, spec)
        );
        return Err(rt.raise(Exc::TypeError, message));
    };
    if string::len(text) == 0 {
        return objects::repr::to_str(rt, this);
    }
    call_method(rt, this, "strftime", &[spec])
}

/// The `format` argument of `strftime(format)` (clinic: `format` positional or keyword).
pub(super) fn strftime_format(rt: &mut Rt, args: &[Value], names: Value) -> PyResult<Value> {
    static PARAMS: Params<1> = Params {
        name: Some("strftime"),
        names: ["format"],
        required: 1,
        positional: 1,
        keywords: true,
    };
    let [format] = parse(rt, &PARAMS, args, names)?;
    if Gc::<string::Str>::downcast(format).is_some() {
        return Ok(format);
    }
    let message = format!(
        "strftime() argument 'format' must be str, not {}",
        clinic::argument_type(rt, format)
    );
    Err(rt.raise(Exc::TypeError, message))
}

/// The `timespec` argument of `isoformat`: an index into [`TIMESPECS`], `None` for `auto`.
pub(super) fn timespec(rt: &mut Rt, value: Value) -> PyResult<Option<usize>> {
    if value.is_missing() {
        return Ok(None);
    }
    let Some(text) = Gc::<string::Str>::downcast(value) else {
        let message = format!(
            "isoformat() argument 'timespec' must be str, not {}",
            clinic::argument_type(rt, value)
        );
        return Err(rt.raise(Exc::TypeError, message));
    };
    let text = text.to_string();
    if text == "auto" {
        return Ok(None);
    }
    match TIMESPECS.iter().position(|&spec| spec == text) {
        Some(index) => Ok(Some(index)),
        None => Err(rt.raise(Exc::ValueError, "Unknown timespec value")),
    }
}

/// The `timespec` values, from the fewest terms.
pub(super) const TIMESPECS: [&str; 5] = [
    "hours",
    "minutes",
    "seconds",
    "milliseconds",
    "microseconds",
];

/// The time part of `isoformat` with `timespec` (`None`: seconds, or microseconds when there
/// are any).
pub(super) fn clock_text(clock: Clock, spec: Option<usize>) -> String {
    let spec = spec.unwrap_or(if clock.us == 0 { 2 } else { 4 });
    let Clock {
        hour,
        minute,
        second,
        us,
        ..
    } = clock;
    match spec {
        0 => format!("{hour:02}"),
        1 => format!("{hour:02}:{minute:02}"),
        2 => format!("{hour:02}:{minute:02}:{second:02}"),
        3 => format!("{hour:02}:{minute:02}:{second:02}.{:03}", us / 1000),
        _ => format!("{hour:02}:{minute:02}:{second:02}.{us:06}"),
    }
}
