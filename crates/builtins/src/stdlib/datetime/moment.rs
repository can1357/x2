//! `datetime.datetime` (`datetime_*` of `_datetimemodule.c`).

use std::time::{SystemTime, UNIX_EPOCH};

use objects::bytes;
use objects::{NativeFn, hashing};

use super::super::time::{self as clock, Round};
use super::date::{date_bytes, date_of_bytes, month_is_sane, pickle_state};
use super::timeofday::{clock_bytes, clock_of_bytes, delta_hash_of, minus, pickled_tzinfo};
use super::*;

/// `datetime.__doc__`.
pub(super) const DOC: &str = "A combination of a date and a time.\n\nThe year, month and day \
     arguments are required. tzinfo may be None, or\nan instance of a tzinfo subclass. The \
     remaining arguments may be ints.";

static NEW_PARAMS: Params<9> = Params {
    name: Some("datetime"),
    names: [
        "year",
        "month",
        "day",
        "hour",
        "minute",
        "second",
        "microsecond",
        "tzinfo",
        "fold",
    ],
    required: 3,
    positional: 8,
    keywords: true,
};

/// `datetime(year, month, day, hour=0, minute=0, second=0, microsecond=0, tzinfo=None, *,
/// fold=0)`, or `datetime(state[, tzinfo])` from a pickle.
fn datetime_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("__new__ receives a class");
    let positional = args.len() - Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len);
    if (1..=2).contains(&positional)
        && let Some(data) =
            pickle_state(rt, args[0], 10, 2, |month| month_is_sane(month & 0x7f), "datetime")?
    {
        let tzinfo = if positional == 2 { args[1] } else { Value::NONE };
        pickled_tzinfo(rt, tzinfo)?;
        let mut data = data;
        let fold = i32::from(data[2] >> 7);
        data[2] &= 0x7f;
        let mut clock = clock_of_bytes(&data[4..]);
        clock.fold = fold;
        return alloc_datetime(rt, class, date_of_bytes(&data), clock, tzinfo);
    }
    let [year, month, day, hour, minute, second, us, tzinfo, fold] =
        parse(rt, &NEW_PARAMS, args, names)?;
    let date = (
        clinic::c_int(rt, year, 0)?,
        clinic::c_int(rt, month, 0)?,
        clinic::c_int(rt, day, 0)?,
    );
    let clock = Clock {
        hour: clinic::c_int(rt, hour, 0)?,
        minute: clinic::c_int(rt, minute, 0)?,
        second: clinic::c_int(rt, second, 0)?,
        us: clinic::c_int(rt, us, 0)?,
        fold: clinic::c_int(rt, fold, 0)?,
    };
    let tzinfo = if tzinfo.is_missing() { Value::NONE } else { tzinfo };
    new_datetime(rt, class, date, clock, tzinfo)
}

/// `utc_to_seconds`: seconds since 0001-01-01 minus one day (ordinal 0).
fn utc_to_seconds(rt: &mut Rt, (year, month, day): (i32, i32, i32), clock: Clock) -> PyResult<i64> {
    if !(MINYEAR..=MAXYEAR).contains(&year) {
        return Err(rt.raise(
            Exc::ValueError,
            format!("year must be in {MINYEAR}..{MAXYEAR}, not {year}"),
        ));
    }
    let ordinal = i64::from(ymd_to_ord(year, month, day));
    Ok(((ordinal * 24 + i64::from(clock.hour)) * 60 + i64::from(clock.minute)) * 60
        + i64::from(clock.second))
}

/// The fields of a broken-down time, seconds clamped to 59 (leap seconds).
fn fields_of(tm: &clock::BrokenDown) -> ((i32, i32, i32), Clock) {
    (
        (tm.year, tm.month, tm.day),
        Clock {
            hour: tm.hour,
            minute: tm.minute,
            second: tm.second.min(59),
            us: 0,
            fold: 0,
        },
    )
}

/// `local(u)`: the local wall time of UTC second `u` (counted as [`utc_to_seconds`] counts).
fn local(rt: &mut Rt, u: i64) -> PyResult<i64> {
    let tm = clock::broken_down(rt, u - EPOCH_SECONDS, true, false)?;
    let (date, clock) = fields_of(&tm);
    let clock = Clock {
        second: tm.second,
        ..clock
    };
    utc_to_seconds(rt, date, clock)
}

/// `datetime_from_timet_and_us`: the local (`local`) or UTC time of `timet` with `us`, the
/// fold detected for naive local times, as `cls`.
fn from_timet(
    rt: &mut Rt,
    cls: Value,
    local_time: bool,
    timet: i64,
    us: i32,
    tzinfo: Value,
) -> PyResult<Value> {
    let tm = clock::broken_down(rt, timet, local_time, false)?;
    let (date, mut clock) = fields_of(&tm);
    clock.us = us;
    if tzinfo.is_none() && local_time {
        let result = utc_to_seconds(rt, date, clock)?;
        let probe = local(rt, EPOCH_SECONDS + timet - MAX_FOLD_SECONDS)?;
        let transition = result - probe - MAX_FOLD_SECONDS;
        if transition < 0 {
            let probe = local(rt, EPOCH_SECONDS + timet + transition)?;
            if probe == result {
                clock.fold = 1;
            }
        }
    }
    new_datetime_subclass(rt, cls, date, clock, tzinfo)
}

/// `tz.fromutc(dt)` (a `timezone` answers directly).
fn fromutc(rt: &mut Rt, tz: Value, dt: Value) -> PyResult<Value> {
    if is_exact(rt, tz, &TIMEZONE_TYPE) && datetime_tzinfo(rt, dt) == tz {
        let offset = read_delta(rt, field(rt, tz, layout::ZONE_OFFSET));
        return add_delta(rt, dt, offset, 1);
    }
    call_method(rt, tz, "fromutc", &[dt])
}

static NOW_PARAMS: Params<1> = Params {
    name: Some("now"),
    names: ["tz"],
    required: 0,
    positional: 1,
    keywords: true,
};

/// The current time as whole seconds and microseconds since the epoch, floored
/// (`PyTime_Time`, `_PyTime_AsTimevalTime_t`).
fn now_parts() -> (i64, i32) {
    let (seconds, nanos) = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(since) => (since.as_secs() as i64, i64::from(since.subsec_nanos())),
        Err(error) => {
            let before = error.duration();
            let nanos = -(before.as_nanos() as i128);
            (
                nanos.div_euclid(1_000_000_000) as i64,
                nanos.rem_euclid(1_000_000_000) as i64,
            )
        }
    };
    (seconds, (nanos / 1000) as i32)
}

/// `datetime.now(tz=None)`.
fn datetime_now(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [tz] = parse(rt, &NOW_PARAMS, args, names)?;
    let tz = if tz.is_missing() { Value::NONE } else { tz };
    check_tzinfo(rt, tz)?;
    let (seconds, us) = now_parts();
    let result = from_timet(rt, class, tz.is_none(), seconds, us, tz)?;
    if tz.is_none() {
        return Ok(result);
    }
    fromutc(rt, tz, result)
}

/// `datetime.utcnow()`.
fn datetime_utcnow(rt: &mut Rt, class: Value) -> PyResult<Value> {
    rt.warn(
        Exc::DeprecationWarning,
        "datetime.datetime.utcnow() is deprecated and scheduled for removal in a future \
         version. Use timezone-aware objects to represent datetimes in UTC: \
         datetime.datetime.now(datetime.UTC).",
        1,
    )?;
    let (seconds, us) = now_parts();
    from_timet(rt, class, false, seconds, us, Value::NONE)
}

/// `datetime_from_timestamp`: rounds `timestamp` half to even to microseconds.
fn from_timestamp(
    rt: &mut Rt,
    class: Value,
    local_time: bool,
    timestamp: Value,
    tzinfo: Value,
) -> PyResult<Value> {
    let (seconds, us) = clock::object_to_fraction(rt, timestamp, 1_000_000, Round::HalfEven)?;
    from_timet(rt, class, local_time, seconds, us as i32, tzinfo)
}

static FROMTIMESTAMP_PARAMS: Params<2> = Params {
    name: Some("fromtimestamp"),
    names: ["timestamp", "tz"],
    required: 1,
    positional: 2,
    keywords: true,
};

/// `datetime.fromtimestamp(timestamp, tz=None)`.
fn datetime_fromtimestamp(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [timestamp, tz] = parse(rt, &FROMTIMESTAMP_PARAMS, args, names)?;
    let tz = if tz.is_missing() { Value::NONE } else { tz };
    check_tzinfo(rt, tz)?;
    let result = from_timestamp(rt, class, tz.is_none(), timestamp, tz)?;
    if tz.is_none() {
        return Ok(result);
    }
    fromutc(rt, tz, result)
}

/// `datetime.utcfromtimestamp(timestamp)`.
fn datetime_utcfromtimestamp(rt: &mut Rt, class: Value, timestamp: Value) -> PyResult<Value> {
    rt.warn(
        Exc::DeprecationWarning,
        "datetime.datetime.utcfromtimestamp() is deprecated and scheduled for removal in a \
         future version. Use timezone-aware objects to represent datetimes in UTC: \
         datetime.datetime.fromtimestamp(timestamp, datetime.UTC).",
        1,
    )?;
    from_timestamp(rt, class, false, timestamp, Value::NONE)
}

fn datetime_strptime(rt: &mut Rt, class: Value, args: &[Value]) -> PyResult<Value> {
    date::strptime(rt, class, args, "_strptime_datetime_datetime")
}

static COMBINE_PARAMS: Params<3> = Params {
    name: Some("combine"),
    names: ["date", "time", "tzinfo"],
    required: 2,
    positional: 3,
    keywords: true,
};

/// `datetime.combine(date, time, tzinfo=<time's tzinfo>)`.
fn datetime_combine(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [date, time, tzinfo] = parse(rt, &COMBINE_PARAMS, args, names)?;
    for (value, key, name, expected) in [
        (date, &DATE_TYPE, "date", "datetime.date"),
        (time, &TIME_TYPE, "time", "datetime.time"),
    ] {
        if !is_a(rt, value, key) {
            let message = format!(
                "combine() argument '{name}' must be {expected}, not {}",
                clinic::argument_type(rt, value)
            );
            return Err(rt.raise(Exc::TypeError, message));
        }
    }
    let tzinfo = if tzinfo.is_missing() {
        time_tzinfo(rt, time)
    } else {
        tzinfo
    };
    let fields = read_date(rt, date);
    let clock = read_time_clock(rt, time);
    new_datetime_subclass(rt, class, fields, clock, tzinfo)
}

/// `datetime.utcoffset()`: `self.tzinfo.utcoffset(self)`.
pub(super) fn utcoffset(rt: &mut Rt, dt: Value) -> PyResult<Value> {
    let tzinfo = datetime_tzinfo(rt, dt);
    zone::call_offset(rt, tzinfo, dt, false)
}

/// `datetime.dst()`: `self.tzinfo.dst(self)`.
pub(super) fn dst(rt: &mut Rt, dt: Value) -> PyResult<Value> {
    let tzinfo = datetime_tzinfo(rt, dt);
    zone::call_offset(rt, tzinfo, dt, true)
}

fn datetime_utcoffset(rt: &mut Rt, this: Value) -> PyResult<Value> {
    utcoffset(rt, this)
}
fn datetime_dst(rt: &mut Rt, this: Value) -> PyResult<Value> {
    dst(rt, this)
}
fn datetime_tzname(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let tzinfo = datetime_tzinfo(rt, this);
    zone::call_tzname(rt, tzinfo, this)
}

/// `add_datetime_timedelta`: `dt + factor * delta` as an instance of `type(dt)` with `dt`'s
/// tzinfo and fold 0.
pub(super) fn add_delta(rt: &mut Rt, dt: Value, delta: Delta, factor: i64) -> PyResult<Value> {
    let fields = object_fields(rt, dt);
    let date = layout::unpack_date(fields.get(layout::DATE).as_int());
    let clock = Clock::unpack(fields.get(layout::DATETIME_TIME).as_int());
    let tzinfo = fields.get(layout::DATETIME_TZINFO);
    let Some((date, clock)) = shift(
        date,
        clock,
        i64::from(delta.days) * factor,
        i64::from(delta.seconds) * factor,
        i64::from(delta.us) * factor,
    ) else {
        return Err(rt.raise(Exc::OverflowError, RANGE_ERROR));
    };
    let class = rt.type_of(dt);
    let datetime = registered(rt, &DATETIME_TYPE);
    if class == datetime {
        return alloc_datetime(rt, datetime, date, clock, tzinfo);
    }
    let class = class.value(rt);
    new_datetime_subclass(rt, class, date, clock, tzinfo)
}

/// `datetime_add(left, right)`.
fn add(rt: &mut Rt, left: Value, right: Value) -> PyResult<Value> {
    if is_a(rt, left, &DATETIME_TYPE) {
        if is_a(rt, right, &TIMEDELTA_TYPE) {
            let delta = read_delta(rt, right);
            return add_delta(rt, left, delta, 1);
        }
    } else if is_a(rt, left, &TIMEDELTA_TYPE) {
        let delta = read_delta(rt, left);
        return add_delta(rt, right, delta, 1);
    }
    Ok(Value::NOT_IMPLEMENTED)
}

fn datetime_add(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    add(rt, this, other)
}
fn datetime_radd(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    add(rt, other, this)
}

/// `left - right` for two datetimes: the naive difference less the offset difference.
fn difference(rt: &mut Rt, left: Value, right: Value) -> PyResult<Value> {
    let mut offset_difference = None;
    if datetime_tzinfo(rt, left) != datetime_tzinfo(rt, right) {
        let offset1 = utcoffset(rt, left)?;
        let offset2 = utcoffset(rt, right)?;
        if offset1.is_none() != offset2.is_none() {
            return Err(rt.raise(
                Exc::TypeError,
                "can't subtract offset-naive and offset-aware datetimes",
            ));
        }
        if offset1 != offset2 && !offset1.is_none() {
            let (d1, d2) = (read_delta(rt, offset1), read_delta(rt, offset2));
            if d1 != d2 {
                offset_difference = Some(d1.total_us() - d2.total_us());
            }
        }
    }
    let (ly, lm, ld) = read_date(rt, left);
    let (ry, rm, rd) = read_date(rt, right);
    let (lc, rc) = (read_datetime_clock(rt, left), read_datetime_clock(rt, right));
    let days = i64::from(ymd_to_ord(ly, lm, ld) - ymd_to_ord(ry, rm, rd));
    let seconds = i64::from(lc.seconds() - rc.seconds());
    let us = i64::from(lc.us - rc.us);
    match offset_difference {
        None => new_delta(rt, days, seconds, us),
        Some(offset) => {
            let class = registered(rt, &TIMEDELTA_TYPE);
            // The naive difference is in range (it is between two datetimes); the offset
            // difference is under two days.
            let total = (i128::from(days) * 86_400 + i128::from(seconds)) * 1_000_000
                + i128::from(us)
                - offset;
            delta_from_us(rt, class, total)
        }
    }
}

/// `datetime_subtract(left, right)`.
fn subtract(rt: &mut Rt, left: Value, right: Value) -> PyResult<Value> {
    if !is_a(rt, left, &DATETIME_TYPE) {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    if is_a(rt, right, &DATETIME_TYPE) {
        return difference(rt, left, right);
    }
    if is_a(rt, right, &TIMEDELTA_TYPE) {
        let delta = read_delta(rt, right);
        return add_delta(rt, left, delta, -1);
    }
    Ok(Value::NOT_IMPLEMENTED)
}

fn datetime_sub(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    subtract(rt, this, other)
}
fn datetime_rsub(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    subtract(rt, other, this)
}

fn datetime_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let (year, month, day) = read_date(rt, this);
    let Clock {
        hour,
        minute,
        second,
        us,
        fold,
    } = read_datetime_clock(rt, this);
    let name = rt.type_name(this);
    let base = if us != 0 {
        format!("{name}({year}, {month}, {day}, {hour}, {minute}, {second}, {us}")
    } else if second != 0 {
        format!("{name}({year}, {month}, {day}, {hour}, {minute}, {second}")
    } else {
        format!("{name}({year}, {month}, {day}, {hour}, {minute}")
    };
    let tzinfo = datetime_tzinfo(rt, this);
    timeofday::repr_suffixes(rt, base, tzinfo, fold, true)
}

/// `datetime.isoformat(sep, timespec)` with the separator's code point.
fn isoformat(rt: &mut Rt, this: Value, sep: u32, spec: Option<usize>) -> PyResult<Value> {
    let (year, month, day) = read_date(rt, this);
    let clock = read_datetime_clock(rt, this);
    let mut points: Vec<u32> = format!("{year:04}-{month:02}-{day:02}")
        .chars()
        .map(u32::from)
        .collect();
    points.push(sep);
    points.extend(text::clock_text(clock, spec).chars().map(u32::from));
    let tzinfo = datetime_tzinfo(rt, this);
    if !tzinfo.is_none() {
        let offset = text::utcoffset_text(rt, ":", tzinfo, this)?;
        points.extend(offset.chars().map(u32::from));
    }
    string::from_code_points(rt, &points)
}

static ISOFORMAT_PARAMS: Params<2> = Params {
    name: Some("isoformat"),
    names: ["sep", "timespec"],
    required: 0,
    positional: 2,
    keywords: true,
};

fn datetime_isoformat(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [sep, spec] = parse(rt, &ISOFORMAT_PARAMS, args, names)?;
    let sep = if sep.is_missing() {
        u32::from('T')
    } else {
        match Gc::<string::Str>::downcast(sep) {
            Some(text) if string::len(text) == 1 => string::code_point_at(text, 0),
            Some(text) => {
                let message = format!(
                    "isoformat(): argument 'sep' must be a unicode character, not a string of \
                     length {}",
                    string::len(text)
                );
                return Err(rt.raise(Exc::TypeError, message));
            }
            None => {
                let message = format!(
                    "isoformat() argument 'sep' must be a unicode character, not {}",
                    clinic::argument_type(rt, sep)
                );
                return Err(rt.raise(Exc::TypeError, message));
            }
        }
    };
    let spec = text::timespec(rt, spec)?;
    isoformat(rt, this, sep, spec)
}

/// `datetime.__str__`: `self.isoformat(' ')`.
fn datetime_str(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if is_exact(rt, this, &DATETIME_TYPE) {
        return isoformat(rt, this, u32::from(' '), None);
    }
    let space = string::from_str(rt, " ")?;
    call_method(rt, this, "isoformat", &[space])
}

fn datetime_ctime(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let date = read_date(rt, this);
    let clock = read_datetime_clock(rt, this);
    text::ctime(rt, date, clock)
}

/// `datetime.strftime(format)` is `date.strftime`: `time.strftime` over `self.timetuple()`.
fn datetime_date(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let (year, month, day) = read_date(rt, this);
    let class = registered(rt, &DATE_TYPE);
    alloc_date(rt, class, year, month, day)
}

fn datetime_time(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let clock = read_datetime_clock(rt, this);
    let class = registered(rt, &TIME_TYPE);
    alloc_time(rt, class, clock, Value::NONE)
}

fn datetime_timetz(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let clock = read_datetime_clock(rt, this);
    let tzinfo = datetime_tzinfo(rt, this);
    let class = registered(rt, &TIME_TYPE);
    alloc_time(rt, class, clock, tzinfo)
}

/// `datetime.timetuple()`: `tm_isdst` from `self.dst()`.
fn datetime_timetuple(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let tzinfo = datetime_tzinfo(rt, this);
    let mut flag = -1;
    if !tzinfo.is_none() {
        let dst = zone::call_offset(rt, tzinfo, this, true)?;
        if !dst.is_none() {
            flag = i32::from(!read_delta(rt, dst).is_zero());
        }
    }
    let date = read_date(rt, this);
    let clock = read_datetime_clock(rt, this);
    text::struct_time(rt, date, clock, flag)
}

/// `local_to_seconds`: the UTC second of a local wall time, `fold` choosing between the two
/// solutions of an ambiguous time and the side of a gap.
fn local_to_seconds(rt: &mut Rt, date: (i32, i32, i32), clock: Clock) -> PyResult<i64> {
    let t = utc_to_seconds(rt, date, clock)?;
    let a = local(rt, t)? - t;
    let u1 = t - a;
    let t1 = local(rt, u1)?;
    let b;
    if t1 == t {
        let u2 = if clock.fold != 0 {
            u1 + MAX_FOLD_SECONDS
        } else {
            u1 - MAX_FOLD_SECONDS
        };
        b = local(rt, u2)? - u2;
        if a == b {
            return Ok(u1);
        }
    } else {
        b = t1 - u1;
    }
    let u2 = t - b;
    let t2 = local(rt, u2)?;
    if t2 == t {
        return Ok(u2);
    }
    if t1 == t {
        return Ok(u1);
    }
    Ok(if clock.fold != 0 { u1.min(u2) } else { u1.max(u2) })
}

/// `datetime.timestamp()`.
fn datetime_timestamp(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let tzinfo = datetime_tzinfo(rt, this);
    if !tzinfo.is_none() {
        let epoch = singleton(rt, &EPOCH);
        let delta = difference(rt, this, epoch)?;
        let us = read_delta(rt, delta).total_us();
        if us.unsigned_abs() <= 1 << 53 {
            return Ok(Value::from_f64(us as f64 / 1e6));
        }
        return call_method(rt, delta, "total_seconds", &[]);
    }
    let date = read_date(rt, this);
    let clock = read_datetime_clock(rt, this);
    let seconds = local_to_seconds(rt, date, clock)?;
    Ok(Value::from_f64(
        (seconds - EPOCH_SECONDS) as f64 + f64::from(clock.us) / 1e6,
    ))
}

/// `datetime.utctimetuple()`: the fields less `self.utcoffset()`, `tm_isdst` 0.
fn datetime_utctimetuple(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let tzinfo = datetime_tzinfo(rt, this);
    let mut utc_self = this;
    if !tzinfo.is_none() {
        let offset = zone::call_offset(rt, tzinfo, this, false)?;
        if !offset.is_none() {
            let offset = read_delta(rt, offset);
            utc_self = add_delta(rt, this, offset, -1)?;
            if !is_a(rt, utc_self, &DATETIME_TYPE) {
                let message = format!(
                    "{}() returned {}, not a datetime",
                    rt.type_name(this),
                    rt.type_name(utc_self)
                );
                return Err(rt.raise(Exc::TypeError, message));
            }
        }
    }
    let date = read_date(rt, utc_self);
    let clock = read_datetime_clock(rt, utc_self);
    text::struct_time(rt, date, clock, 0)
}

/// `local_timezone_from_timestamp`: the local zone (name and offset) at `timestamp`.
fn local_timezone_at(rt: &mut Rt, timestamp: i64) -> PyResult<Value> {
    let tm = clock::broken_down(rt, timestamp, true, true)?;
    let delta = new_delta(rt, 0, tm.gmtoff, 0)?;
    let name = match &tm.zone {
        Some(zone) => super::super::locale::decode_locale_escaped(rt, zone.to_bytes())?,
        None => Value::NONE,
    };
    zone::new_timezone(rt, delta, name)
}

/// `local_timezone_from_local`: the local zone in effect at the naive local time `dt`.
fn local_timezone_of_local(rt: &mut Rt, dt: Value) -> PyResult<Value> {
    let date = read_date(rt, dt);
    let clock = read_datetime_clock(rt, dt);
    let mut seconds = local_to_seconds(rt, date, clock)?;
    let flipped = Clock {
        fold: 1 - clock.fold,
        ..clock
    };
    let other = local_to_seconds(rt, date, flipped)?;
    if other != seconds && (other > seconds) == (clock.fold != 0) {
        seconds = other;
    }
    local_timezone_at(rt, seconds - EPOCH_SECONDS)
}

/// `local_timezone(utc_time)`: the local zone at a UTC time.
fn local_timezone_of_utc(rt: &mut Rt, utc_time: Value) -> PyResult<Value> {
    let (year, month, day) = read_date(rt, utc_time);
    let clock = read_datetime_clock(rt, utc_time);
    let seconds = (i64::from(ymd_to_ord(year, month, day)) - EPOCH_ORDINAL) * 86_400
        + i64::from(clock.seconds());
    local_timezone_at(rt, seconds)
}

static ASTIMEZONE_PARAMS: Params<1> = Params {
    name: Some("astimezone"),
    names: ["tz"],
    required: 0,
    positional: 1,
    keywords: true,
};

/// `datetime.astimezone(tz=None)`.
fn datetime_astimezone(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [tz] = parse(rt, &ASTIMEZONE_PARAMS, args, names)?;
    let tz = if tz.is_missing() { Value::NONE } else { tz };
    check_tzinfo(rt, tz)?;
    let mut self_tzinfo = datetime_tzinfo(rt, this);
    let offset = loop {
        if self_tzinfo.is_none() {
            self_tzinfo = local_timezone_of_local(rt, this)?;
        }
        if self_tzinfo == tz {
            return Ok(this);
        }
        let offset = zone::call_offset(rt, self_tzinfo, this, false)?;
        if !offset.is_none() {
            break offset;
        }
        self_tzinfo = Value::NONE;
    };
    let offset = read_delta(rt, offset);
    let result = add_delta(rt, this, offset, -1)?;
    if !is_a(rt, result, &DATETIME_TYPE) {
        let message = format!(
            "{}() returned {}, not a datetime",
            rt.type_name(this),
            rt.type_name(result)
        );
        return Err(rt.raise(Exc::TypeError, message));
    }
    // The fresh result becomes UTC, then takes the target zone, in place.
    let utc = utc(rt);
    set_field(rt, result, layout::DATETIME_TZINFO, utc);
    set_field(rt, result, layout::DATE_HASH, Value::UNBOUND);
    let tz = if tz.is_none() {
        local_timezone_of_utc(rt, result)?
    } else {
        tz
    };
    set_field(rt, result, layout::DATETIME_TZINFO, tz);
    fromutc(rt, tz, result)
}

static REPLACE_PARAMS: Params<9> = Params {
    name: Some("replace"),
    names: [
        "year",
        "month",
        "day",
        "hour",
        "minute",
        "second",
        "microsecond",
        "tzinfo",
        "fold",
    ],
    required: 0,
    positional: 8,
    keywords: true,
};

/// `datetime.replace(...)` (and `__replace__`).
fn datetime_replace(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [year, month, day, hour, minute, second, us, tzinfo, fold] =
        parse(rt, &REPLACE_PARAMS, args, names)?;
    let (old_year, old_month, old_day) = read_date(rt, this);
    let old = read_datetime_clock(rt, this);
    let date = (
        clinic::c_int(rt, year, old_year)?,
        clinic::c_int(rt, month, old_month)?,
        clinic::c_int(rt, day, old_day)?,
    );
    let clock = Clock {
        hour: clinic::c_int(rt, hour, old.hour)?,
        minute: clinic::c_int(rt, minute, old.minute)?,
        second: clinic::c_int(rt, second, old.second)?,
        us: clinic::c_int(rt, us, old.us)?,
        fold: clinic::c_int(rt, fold, old.fold)?,
    };
    let tzinfo = if tzinfo.is_missing() {
        datetime_tzinfo(rt, this)
    } else {
        tzinfo
    };
    let class = rt.type_of(this).value(rt);
    new_datetime_subclass(rt, class, date, clock, tzinfo)
}

/// The `data` order of a datetime: the packed date, then the time without its fold.
fn data_order(rt: &Rt, dt: Value) -> (i64, i64) {
    (
        int_field(rt, dt, layout::DATE),
        layout::time_order(int_field(rt, dt, layout::DATETIME_TIME)),
    )
}

/// `dt` with its fold flipped, as an instance of `type(dt)` (`flip_fold`), and its
/// `utcoffset()`.
fn flipped_offset(rt: &mut Rt, dt: Value) -> PyResult<Value> {
    let date = read_date(rt, dt);
    let mut clock = read_datetime_clock(rt, dt);
    clock.fold = 1 - clock.fold;
    let tzinfo = datetime_tzinfo(rt, dt);
    let class = rt.type_of(dt);
    let flipped = new_datetime(rt, class, date, clock, tzinfo)?;
    utcoffset(rt, flipped)
}

/// `pep495_eq_exception`: whether either operand's offset depends on its fold.
fn fold_dependent(
    rt: &mut Rt,
    this: Value,
    other: Value,
    offset1: Value,
    offset2: Value,
) -> PyResult<bool> {
    for (dt, offset) in [(this, offset1), (other, offset2)] {
        let flipped = flipped_offset(rt, dt)?;
        if flipped != offset && offset_differs(rt, flipped, offset) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `delta_cmp(a, b) != 0` for offsets that may be `None` (C compares their fields as read).
fn offset_differs(rt: &Rt, a: Value, b: Value) -> bool {
    if a.is_none() || b.is_none() {
        return a != b;
    }
    read_delta(rt, a) != read_delta(rt, b)
}

/// `datetime_richcompare`.
fn compare(rt: &mut Rt, this: Value, other: Value, op: RichOp) -> PyResult<Value> {
    if !is_a(rt, other, &DATETIME_TYPE) {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    if datetime_tzinfo(rt, this) == datetime_tzinfo(rt, other) {
        return Ok(compare_result(
            data_order(rt, this).cmp(&data_order(rt, other)),
            op,
        ));
    }
    let offset1 = utcoffset(rt, this)?;
    let offset2 = utcoffset(rt, other)?;
    let equality = matches!(op, RichOp::Eq | RichOp::Ne);
    if offset1 == offset2
        || (!offset1.is_none()
            && !offset2.is_none()
            && read_delta(rt, offset1) == read_delta(rt, offset2))
    {
        let mut order = data_order(rt, this).cmp(&data_order(rt, other));
        if equality
            && order.is_eq()
            && fold_dependent(rt, this, other, offset1, offset2)?
        {
            order = core::cmp::Ordering::Greater;
        }
        return Ok(compare_result(order, op));
    }
    if !offset1.is_none() && !offset2.is_none() {
        let delta = difference(rt, this, other)?;
        let delta = read_delta(rt, delta);
        let mut order = if delta.days != 0 {
            delta.days.cmp(&0)
        } else if delta.seconds | delta.us != 0 {
            core::cmp::Ordering::Greater
        } else {
            core::cmp::Ordering::Equal
        };
        if equality
            && order.is_eq()
            && fold_dependent(rt, this, other, offset1, offset2)?
        {
            order = core::cmp::Ordering::Greater;
        }
        return Ok(compare_result(order, op));
    }
    match op {
        RichOp::Eq => Ok(Value::FALSE),
        RichOp::Ne => Ok(Value::TRUE),
        _ => Err(rt.raise(
            Exc::TypeError,
            "can't compare offset-naive and offset-aware datetimes",
        )),
    }
}

fn datetime_eq(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, RichOp::Eq)
}
fn datetime_ne(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, RichOp::Ne)
}
fn datetime_lt(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, RichOp::Lt)
}
fn datetime_le(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, RichOp::Le)
}
fn datetime_gt(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, RichOp::Gt)
}
fn datetime_ge(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, RichOp::Ge)
}

/// The `data` bytes of a datetime (fold excluded).
fn data_bytes(rt: &Rt, dt: Value) -> [u8; 10] {
    let date = date_bytes(read_date(rt, dt));
    let clock = clock_bytes(read_datetime_clock(rt, dt));
    let mut data = [0; 10];
    data[..4].copy_from_slice(&date);
    data[4..].copy_from_slice(&clock);
    data
}

/// `datetime_hash`: the `data` bytes when naive, else the UTC moment as a timedelta (the
/// offset taken at fold 0).
fn datetime_hash(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let cached = field(rt, this, layout::DATE_HASH);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    let date = read_date(rt, this);
    let clock = read_datetime_clock(rt, this);
    let subject = if clock.fold != 0 {
        let tzinfo = datetime_tzinfo(rt, this);
        let class = rt.type_of(this);
        new_datetime(rt, class, date, Clock { fold: 0, ..clock }, tzinfo)?
    } else {
        this
    };
    let offset = utcoffset(rt, subject)?;
    let hash = if offset.is_none() {
        hashing::hash_bytes(rt, &data_bytes(rt, this))
    } else {
        let days = i128::from(ymd_to_ord(date.0, date.1, date.2));
        let local = (days * 86_400 + i128::from(clock.seconds())) * 1_000_000 + i128::from(clock.us);
        let utc = minus(local, read_delta(rt, offset));
        delta_hash_of(rt, utc)?
    };
    let hash = int::from_i64(rt, hash)?;
    set_field(rt, this, layout::DATE_HASH, hash);
    Ok(hash)
}

/// `datetime_getstate`: `(data,)` or `(data, tzinfo)`, the fold in the month's high bit from
/// protocol 4.
fn state(rt: &mut Rt, this: Value, proto: i64) -> PyResult<Value> {
    let mut data = data_bytes(rt, this);
    if proto > 3 && read_datetime_clock(rt, this).fold != 0 {
        data[2] |= 0x80;
    }
    let data = bytes::from_bytes(rt, &data)?;
    let tzinfo = datetime_tzinfo(rt, this);
    if tzinfo.is_none() {
        tuple::from_slice(rt, &[data])
    } else {
        tuple::from_slice(rt, &[data, tzinfo])
    }
}

fn datetime_reduce_ex(rt: &mut Rt, this: Value, proto: Value) -> PyResult<Value> {
    let proto = timeofday::protocol(rt, proto)?;
    let state = state(rt, this, proto)?;
    let class = rt.type_of(this).value(rt);
    tuple::from_slice(rt, &[class, state])
}

fn datetime_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let state = state(rt, this, 2)?;
    let class = rt.type_of(this).value(rt);
    tuple::from_slice(rt, &[class, state])
}

fn hour(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(small(i64::from(read_datetime_clock(rt, this).hour)))
}
fn minute(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(small(i64::from(read_datetime_clock(rt, this).minute)))
}
fn second(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(small(i64::from(read_datetime_clock(rt, this).second)))
}
fn microsecond(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(small(i64::from(read_datetime_clock(rt, this).us)))
}
fn tzinfo(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(datetime_tzinfo(rt, this))
}
fn fold(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(small(i64::from(read_datetime_clock(rt, this).fold)))
}

typed_binary!(ADD_SIG, add_typed, datetime_add, CALLING);
typed_binary!(SUB_SIG, sub_typed, datetime_sub, CALLING);
typed_binary!(EQ_SIG, eq_typed, datetime_eq, CALLING);
typed_binary!(LT_SIG, lt_typed, datetime_lt, CALLING);

/// The namespace of `datetime`.
pub(super) static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(datetime_new)),
    MethodDef::method("__repr__", NativeFn::NoArgs(datetime_repr)),
    MethodDef::method("__hash__", NativeFn::NoArgs(datetime_hash)),
    MethodDef::method("__str__", NativeFn::NoArgs(datetime_str)),
    MethodDef::method("__eq__", NativeFn::OneArg(datetime_eq)).with_sig(&EQ_SIG),
    MethodDef::method("__ne__", NativeFn::OneArg(datetime_ne)),
    MethodDef::method("__lt__", NativeFn::OneArg(datetime_lt)).with_sig(&LT_SIG),
    MethodDef::method("__le__", NativeFn::OneArg(datetime_le)),
    MethodDef::method("__gt__", NativeFn::OneArg(datetime_gt)),
    MethodDef::method("__ge__", NativeFn::OneArg(datetime_ge)),
    MethodDef::method("__add__", NativeFn::OneArg(datetime_add)).with_sig(&ADD_SIG),
    MethodDef::method("__radd__", NativeFn::OneArg(datetime_radd)),
    MethodDef::method("__sub__", NativeFn::OneArg(datetime_sub)).with_sig(&SUB_SIG),
    MethodDef::method("__rsub__", NativeFn::OneArg(datetime_rsub)),
    MethodDef::class_method("now", NativeFn::Keywords(datetime_now)).with_doc(
        "now($type, /, tz=None)\n--\n\nReturns new datetime object representing current time \
         local to tz.\n\n  tz\n    Timezone object.\n\nIf no tz is specified, uses local \
         timezone.",
    ),
    MethodDef::class_method("utcnow", NativeFn::NoArgs(datetime_utcnow))
        .with_doc("utcnow($type, /)\n--\n\nReturn a new datetime representing UTC day and time."),
    MethodDef::class_method("fromtimestamp", NativeFn::Keywords(datetime_fromtimestamp))
        .with_doc(
            "fromtimestamp($type, /, timestamp, tz=None)\n--\n\nCreate a datetime from a POSIX \
             timestamp.\n\nThe timestamp is a number, e.g. created via time.time(), that \
             is\ninterpreted as local time.",
        ),
    MethodDef::class_method(
        "utcfromtimestamp",
        NativeFn::OneArg(datetime_utcfromtimestamp),
    )
    .with_doc(
        "utcfromtimestamp($type, timestamp, /)\n--\n\nCreate a naive UTC datetime from a POSIX \
         timestamp.",
    ),
    MethodDef::class_method(
        "strptime",
        NativeFn::Positional {
            min: 0,
            max: NativeFn::VARARGS,
            f: datetime_strptime,
        },
    )
    .with_doc(
        "strptime($type, string, format, /)\n--\n\nParse string according to the given date \
         and time format (like time.strptime()).\n\nFor a list of supported format codes, see \
         the documentation:\n    https://docs.python.org/3/library/datetime.html#format-codes",
    ),
    MethodDef::class_method("combine", NativeFn::Keywords(datetime_combine)).with_doc(
        "combine($type, /, date, time, tzinfo=<unrepresentable>)\n--\n\nConstruct a datetime \
         from a given date and a given time.",
    ),
    MethodDef::class_method("fromisoformat", NativeFn::OneArg(iso::datetime_fromisoformat))
        .with_doc(
            "fromisoformat($type, string, /)\n--\n\nConstruct a date from a string in ISO 8601 \
             format.",
        ),
    MethodDef::method("date", NativeFn::NoArgs(datetime_date))
        .with_doc("date($self, /)\n--\n\nReturn date object with same year, month and day."),
    MethodDef::method("time", NativeFn::NoArgs(datetime_time)).with_doc(
        "time($self, /)\n--\n\nReturn time object with same time but with tzinfo=None.",
    ),
    MethodDef::method("timetz", NativeFn::NoArgs(datetime_timetz))
        .with_doc("timetz($self, /)\n--\n\nReturn time object with same time and tzinfo."),
    MethodDef::method("ctime", NativeFn::NoArgs(datetime_ctime))
        .with_doc("ctime($self, /)\n--\n\nReturn ctime() style string."),
    MethodDef::method("timetuple", NativeFn::NoArgs(datetime_timetuple))
        .with_doc("timetuple($self, /)\n--\n\nReturn time tuple, compatible with time.localtime()."),
    MethodDef::method("timestamp", NativeFn::NoArgs(datetime_timestamp))
        .with_doc("timestamp($self, /)\n--\n\nReturn POSIX timestamp as float."),
    MethodDef::method("utctimetuple", NativeFn::NoArgs(datetime_utctimetuple)).with_doc(
        "utctimetuple($self, /)\n--\n\nReturn UTC time tuple, compatible with time.localtime().",
    ),
    MethodDef::method("isoformat", NativeFn::Keywords(datetime_isoformat)).with_doc(
        "isoformat($self, /, sep='T', timespec='auto')\n--\n\nReturn the time formatted \
         according to ISO.\n\nThe full format looks like 'YYYY-MM-DD HH:MM:SS.mmmmmm'.\nBy \
         default, the fractional part is omitted if self.microsecond == 0.\n\nIf self.tzinfo \
         is not None, the UTC offset is also attached, giving\na full format of 'YYYY-MM-DD \
         HH:MM:SS.mmmmmm+HH:MM'.\n\nOptional argument sep specifies the separator between \
         date and\ntime, default 'T'.\n\nThe optional argument timespec specifies the number \
         of additional\nterms of the time to include. Valid options are 'auto', \
         'hours',\n'minutes', 'seconds', 'milliseconds' and 'microseconds'.",
    ),
    MethodDef::method("utcoffset", NativeFn::NoArgs(datetime_utcoffset))
        .with_doc("utcoffset($self, /)\n--\n\nReturn self.tzinfo.utcoffset(self)."),
    MethodDef::method("tzname", NativeFn::NoArgs(datetime_tzname))
        .with_doc("tzname($self, /)\n--\n\nReturn self.tzinfo.tzname(self)."),
    MethodDef::method("dst", NativeFn::NoArgs(datetime_dst))
        .with_doc("dst($self, /)\n--\n\nReturn self.tzinfo.dst(self)."),
    MethodDef::method("replace", NativeFn::Keywords(datetime_replace)).with_doc(
        "replace($self, /, year=unchanged, month=unchanged, day=unchanged,\n        \
         hour=unchanged, minute=unchanged, second=unchanged,\n        microsecond=unchanged, \
         tzinfo=unchanged, *, fold=unchanged)\n--\n\nReturn datetime with new specified \
         fields.",
    ),
    MethodDef::method("__replace__", NativeFn::Keywords(datetime_replace))
        .with_doc("__replace__($self, /, **changes)\n--\n\nThe same as replace()."),
    MethodDef::method("astimezone", NativeFn::Keywords(datetime_astimezone))
        .with_doc("astimezone($self, /, tz=None)\n--\n\nConvert to local time in new timezone tz."),
    MethodDef::method("__reduce_ex__", NativeFn::OneArg(datetime_reduce_ex))
        .with_doc("__reduce_ex__($self, proto, /)\n--\n\n"),
    MethodDef::method("__reduce__", NativeFn::NoArgs(datetime_reduce))
        .with_doc("__reduce__($self, /)\n--\n\n"),
    MethodDef::getter("hour", hour),
    MethodDef::getter("minute", minute),
    MethodDef::getter("second", second),
    MethodDef::getter("microsecond", microsecond),
    MethodDef::getter("tzinfo", tzinfo),
    MethodDef::getter("fold", fold),
];
