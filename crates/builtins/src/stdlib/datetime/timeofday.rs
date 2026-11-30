//! `datetime.time` (`time_*` of `_datetimemodule.c`).

use objects::bytes;
use objects::{NativeFn, hashing};

use super::*;

/// `time.__doc__`.
pub(super) const DOC: &str = "Time with time zone.\n\nAll arguments are optional. tzinfo may be \
     None, or an instance of\na tzinfo subclass. The remaining arguments may be ints.";

/// The `data` bytes of a time of day: hour, minute, second, microsecond (big-endian).
pub(super) fn clock_bytes(clock: Clock) -> [u8; 3 + 3] {
    let us = clock.us;
    [
        clock.hour as u8,
        clock.minute as u8,
        clock.second as u8,
        (us >> 16) as u8,
        (us >> 8) as u8,
        us as u8,
    ]
}

/// The time of day of `data` bytes, fold 0.
pub(super) fn clock_of_bytes(data: &[u8]) -> Clock {
    Clock {
        hour: i32::from(data[0]),
        minute: i32::from(data[1]),
        second: i32::from(data[2]),
        us: i32::from(data[3]) << 16 | i32::from(data[4]) << 8 | i32::from(data[5]),
        fold: 0,
    }
}

/// The tzinfo of a pickled `time` or `datetime`: `None` or a `tzinfo`, else
/// `TypeError("bad tzinfo state arg")`.
pub(super) fn pickled_tzinfo(rt: &mut Rt, tzinfo: Value) -> PyResult<()> {
    if tzinfo.is_none() || is_a(rt, tzinfo, &TZINFO_TYPE) {
        Ok(())
    } else {
        Err(rt.raise(Exc::TypeError, "bad tzinfo state arg"))
    }
}

static NEW_PARAMS: Params<6> = Params {
    name: Some("time"),
    names: ["hour", "minute", "second", "microsecond", "tzinfo", "fold"],
    required: 0,
    positional: 5,
    keywords: true,
};

/// `time(hour=0, minute=0, second=0, microsecond=0, tzinfo=None, *, fold=0)`, or
/// `time(state[, tzinfo])` from a pickle.
fn time_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("__new__ receives a class");
    let positional = args.len() - Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len);
    if (1..=2).contains(&positional)
        && let Some(data) = date::pickle_state(rt, args[0], 6, 0, |hour| hour & 0x7f < 24, "time")?
    {
        let tzinfo = if positional == 2 { args[1] } else { Value::NONE };
        pickled_tzinfo(rt, tzinfo)?;
        let mut clock = clock_of_bytes(&data);
        if data[0] & 0x80 != 0 {
            clock.hour -= 128;
            clock.fold = 1;
        }
        return alloc_time(rt, class, clock, tzinfo);
    }
    let [hour, minute, second, us, tzinfo, fold] = parse(rt, &NEW_PARAMS, args, names)?;
    let clock = Clock {
        hour: clinic::c_int(rt, hour, 0)?,
        minute: clinic::c_int(rt, minute, 0)?,
        second: clinic::c_int(rt, second, 0)?,
        us: clinic::c_int(rt, us, 0)?,
        fold: clinic::c_int(rt, fold, 0)?,
    };
    let tzinfo = if tzinfo.is_missing() { Value::NONE } else { tzinfo };
    new_time(rt, class, clock, tzinfo)
}

fn time_strptime(rt: &mut Rt, class: Value, args: &[Value]) -> PyResult<Value> {
    date::strptime(rt, class, args, "_strptime_datetime_time")
}

fn hour(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(small(i64::from(read_time_clock(rt, this).hour)))
}
fn minute(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(small(i64::from(read_time_clock(rt, this).minute)))
}
fn second(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(small(i64::from(read_time_clock(rt, this).second)))
}
fn microsecond(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(small(i64::from(read_time_clock(rt, this).us)))
}
fn tzinfo(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(time_tzinfo(rt, this))
}
fn fold(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(small(i64::from(read_time_clock(rt, this).fold)))
}

/// `time.utcoffset()`: `self.tzinfo.utcoffset(None)`.
fn utcoffset_of(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let tzinfo = time_tzinfo(rt, this);
    zone::call_offset(rt, tzinfo, Value::NONE, false)
}

fn time_utcoffset(rt: &mut Rt, this: Value) -> PyResult<Value> {
    utcoffset_of(rt, this)
}

fn time_dst(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let tzinfo = time_tzinfo(rt, this);
    zone::call_offset(rt, tzinfo, Value::NONE, true)
}

fn time_tzname(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let tzinfo = time_tzinfo(rt, this);
    zone::call_tzname(rt, tzinfo, Value::NONE)
}

/// `", tzinfo=%R"` and `", fold=1"` before the closing parenthesis of a repr.
pub(super) fn repr_suffixes(
    rt: &mut Rt,
    base: String,
    tzinfo: Value,
    fold: i32,
    fold_first: bool,
) -> PyResult<Value> {
    let mut points: Vec<u32> = base.chars().map(u32::from).collect();
    let fold_text = format!(", fold={fold}");
    let push_fold = |points: &mut Vec<u32>| {
        if fold != 0 {
            points.extend(fold_text.chars().map(u32::from));
        }
    };
    if fold_first {
        push_fold(&mut points);
    }
    if !tzinfo.is_none() {
        let shown = objects::repr::repr(rt, tzinfo)?;
        let shown = Gc::<string::Str>::downcast(shown).expect("repr is a str");
        points.extend(", tzinfo=".chars().map(u32::from));
        points.extend(string::code_points(shown));
    }
    if !fold_first {
        push_fold(&mut points);
    }
    points.push(u32::from(')'));
    string::from_code_points(rt, &points)
}

fn time_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let clock = read_time_clock(rt, this);
    let Clock {
        hour,
        minute,
        second,
        us,
        fold,
    } = clock;
    let name = rt.type_name(this);
    let base = if us != 0 {
        format!("{name}({hour}, {minute}, {second}, {us}")
    } else if second != 0 {
        format!("{name}({hour}, {minute}, {second}")
    } else {
        format!("{name}({hour}, {minute}")
    };
    let tzinfo = time_tzinfo(rt, this);
    repr_suffixes(rt, base, tzinfo, fold, false)
}

/// `time.isoformat()` with the timespec index (`None`: auto).
fn isoformat(rt: &mut Rt, this: Value, spec: Option<usize>) -> PyResult<Value> {
    let clock = read_time_clock(rt, this);
    let mut result = text::clock_text(clock, spec);
    let tzinfo = time_tzinfo(rt, this);
    if !tzinfo.is_none() {
        result.push_str(&text::utcoffset_text(rt, ":", tzinfo, Value::NONE)?);
    }
    string::from_str(rt, &result)
}

static ISOFORMAT_PARAMS: Params<1> = Params {
    name: Some("isoformat"),
    names: ["timespec"],
    required: 0,
    positional: 1,
    keywords: true,
};

fn time_isoformat(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [spec] = parse(rt, &ISOFORMAT_PARAMS, args, names)?;
    let spec = text::timespec(rt, spec)?;
    isoformat(rt, this, spec)
}

/// `time.__str__`: `self.isoformat()`.
fn time_str(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if is_exact(rt, this, &TIME_TYPE) {
        return isoformat(rt, this, None);
    }
    call_method(rt, this, "isoformat", &[])
}

/// `time.strftime(format)`: over `(1900, 1, 1, hour, minute, second, 0, 1, -1)`.
fn time_strftime(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let format = text::strftime_format(rt, args, names)?;
    let clock = read_time_clock(rt, this);
    let fields = [1900, 1, 1, clock.hour, clock.minute, clock.second, 0, 1, -1]
        .map(|field| small(i64::from(field)));
    let timetuple = tuple::from_slice(rt, &fields)?;
    text::strftime(rt, this, format, timetuple, Value::NONE)
}

fn time_format(rt: &mut Rt, this: Value, spec: Value) -> PyResult<Value> {
    text::format(rt, this, spec)
}

/// `time_richcompare`.
fn compare(rt: &mut Rt, this: Value, other: Value, op: RichOp) -> PyResult<Value> {
    if !is_a(rt, other, &TIME_TYPE) {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    let (mine, theirs) = (read_time_clock(rt, this), read_time_clock(rt, other));
    let by_fields = |op| {
        compare_result(
            layout::time_order(mine.pack()).cmp(&layout::time_order(theirs.pack())),
            op,
        )
    };
    if time_tzinfo(rt, this) == time_tzinfo(rt, other) {
        return Ok(by_fields(op));
    }
    let offset1 = utcoffset_of(rt, this)?;
    let offset2 = utcoffset_of(rt, other)?;
    if offset1 == offset2
        || (!offset1.is_none()
            && !offset2.is_none()
            && read_delta(rt, offset1) == read_delta(rt, offset2))
    {
        return Ok(by_fields(op));
    }
    if !offset1.is_none() && !offset2.is_none() {
        let (d1, d2) = (read_delta(rt, offset1), read_delta(rt, offset2));
        let seconds1 = i64::from(mine.seconds()) - i64::from(d1.days) * 86_400 - i64::from(d1.seconds);
        let seconds2 =
            i64::from(theirs.seconds()) - i64::from(d2.days) * 86_400 - i64::from(d2.seconds);
        let order = seconds1.cmp(&seconds2).then(mine.us.cmp(&theirs.us));
        return Ok(compare_result(order, op));
    }
    match op {
        RichOp::Eq => Ok(Value::FALSE),
        RichOp::Ne => Ok(Value::TRUE),
        _ => Err(rt.raise(
            Exc::TypeError,
            "can't compare offset-naive and offset-aware times",
        )),
    }
}

fn time_eq(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, RichOp::Eq)
}
fn time_ne(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, RichOp::Ne)
}
fn time_lt(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, RichOp::Lt)
}
fn time_le(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, RichOp::Le)
}
fn time_gt(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, RichOp::Gt)
}
fn time_ge(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, RichOp::Ge)
}

/// The hash of the `timedelta` `delta` (`hash((days, seconds, microseconds))`).
pub(super) fn delta_hash_of(rt: &mut Rt, delta: Delta) -> PyResult<i64> {
    let fields = [delta.days, delta.seconds, delta.us].map(|part| small(i64::from(part)));
    let state = tuple::from_slice(rt, &fields)?;
    hashing::hash(rt, state)
}

/// `left - right` as a normalized delta (no range check: both are small).
pub(super) fn minus(left: i128, right: Delta) -> Delta {
    let us = left - right.total_us();
    let seconds = us.div_euclid(1_000_000);
    Delta {
        days: seconds.div_euclid(86_400) as i32,
        seconds: seconds.rem_euclid(86_400) as i32,
        us: us.rem_euclid(1_000_000) as i32,
    }
}

/// `time_hash`: the `data` bytes when naive, else the UTC time of day as a timedelta.
fn time_hash(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let cached = field(rt, this, layout::TIME_HASH);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    let offset = utcoffset_of(rt, this)?;
    let clock = read_time_clock(rt, this);
    let hash = if offset.is_none() {
        hashing::hash_bytes(rt, &clock_bytes(clock))
    } else {
        let local = i128::from(clock.seconds()) * 1_000_000 + i128::from(clock.us);
        let utc = minus(local, read_delta(rt, offset));
        delta_hash_of(rt, utc)?
    };
    let hash = int::from_i64(rt, hash)?;
    set_field(rt, this, layout::TIME_HASH, hash);
    Ok(hash)
}

static REPLACE_PARAMS: Params<6> = Params {
    name: Some("replace"),
    names: ["hour", "minute", "second", "microsecond", "tzinfo", "fold"],
    required: 0,
    positional: 5,
    keywords: true,
};

/// `time.replace(...)` (and `__replace__`).
fn time_replace(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [hour, minute, second, us, tzinfo, fold] = parse(rt, &REPLACE_PARAMS, args, names)?;
    let old = read_time_clock(rt, this);
    let clock = Clock {
        hour: clinic::c_int(rt, hour, old.hour)?,
        minute: clinic::c_int(rt, minute, old.minute)?,
        second: clinic::c_int(rt, second, old.second)?,
        us: clinic::c_int(rt, us, old.us)?,
        fold: clinic::c_int(rt, fold, old.fold)?,
    };
    let tzinfo = if tzinfo.is_missing() {
        time_tzinfo(rt, this)
    } else {
        tzinfo
    };
    let class = rt.type_of(this).value(rt);
    new_time_subclass(rt, class, clock, tzinfo)
}

/// `time_getstate`: `(data,)` or `(data, tzinfo)`, the fold in the hour's high bit from
/// protocol 4.
fn state(rt: &mut Rt, this: Value, proto: i64) -> PyResult<Value> {
    let clock = read_time_clock(rt, this);
    let mut data = clock_bytes(clock);
    if proto > 3 && clock.fold != 0 {
        data[0] |= 0x80;
    }
    let data = bytes::from_bytes(rt, &data)?;
    let tzinfo = time_tzinfo(rt, this);
    if tzinfo.is_none() {
        tuple::from_slice(rt, &[data])
    } else {
        tuple::from_slice(rt, &[data, tzinfo])
    }
}

/// The `proto` argument of `__reduce_ex__` (`PyArg` `i`).
pub(super) fn protocol(rt: &mut Rt, proto: Value) -> PyResult<i64> {
    Ok(i64::from(arg_int(rt, proto)?))
}

fn time_reduce_ex(rt: &mut Rt, this: Value, proto: Value) -> PyResult<Value> {
    let proto = protocol(rt, proto)?;
    let state = state(rt, this, proto)?;
    let class = rt.type_of(this).value(rt);
    tuple::from_slice(rt, &[class, state])
}

fn time_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let state = state(rt, this, 2)?;
    let class = rt.type_of(this).value(rt);
    tuple::from_slice(rt, &[class, state])
}

/// The namespace of `time`.
pub(super) static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(time_new)),
    MethodDef::method("__repr__", NativeFn::NoArgs(time_repr)),
    MethodDef::method("__hash__", NativeFn::NoArgs(time_hash)),
    MethodDef::method("__str__", NativeFn::NoArgs(time_str)),
    MethodDef::method("__eq__", NativeFn::OneArg(time_eq)),
    MethodDef::method("__ne__", NativeFn::OneArg(time_ne)),
    MethodDef::method("__lt__", NativeFn::OneArg(time_lt)),
    MethodDef::method("__le__", NativeFn::OneArg(time_le)),
    MethodDef::method("__gt__", NativeFn::OneArg(time_gt)),
    MethodDef::method("__ge__", NativeFn::OneArg(time_ge)),
    MethodDef::class_method("fromisoformat", NativeFn::OneArg(iso::time_fromisoformat)).with_doc(
        "fromisoformat($type, string, /)\n--\n\nConstruct a time from a string in ISO 8601 \
         format.",
    ),
    MethodDef::class_method(
        "strptime",
        NativeFn::Positional {
            min: 0,
            max: NativeFn::VARARGS,
            f: time_strptime,
        },
    )
    .with_doc(
        "strptime($type, string, format, /)\n--\n\nParse string according to the given time \
         format (like time.strptime()).\n\nFor a list of supported format codes, see the \
         documentation:\n    https://docs.python.org/3/library/datetime.html#format-codes",
    ),
    MethodDef::method("isoformat", NativeFn::Keywords(time_isoformat)).with_doc(
        "isoformat($self, /, timespec='auto')\n--\n\nReturn the time formatted according to \
         ISO.\n\nThe full format is 'HH:MM:SS.mmmmmm+zz:zz'. By default, the\nfractional part \
         is omitted if self.microsecond == 0.\n\nThe optional argument timespec specifies the \
         number of additional\nterms of the time to include. Valid options are 'auto', \
         'hours',\n'minutes', 'seconds', 'milliseconds' and 'microseconds'.",
    ),
    MethodDef::method("strftime", NativeFn::Keywords(time_strftime)).with_doc(
        "strftime($self, /, format)\n--\n\nFormat using strftime().\n\nThe date part of the \
         timestamp passed to underlying strftime should\nnot be used.\n\nFor a list of \
         supported format codes, see the documentation:\n    \
         https://docs.python.org/3/library/datetime.html#format-codes",
    ),
    MethodDef::method("__format__", NativeFn::OneArg(time_format))
        .with_doc("__format__($self, format, /)\n--\n\nFormats self with strftime."),
    MethodDef::method("utcoffset", NativeFn::NoArgs(time_utcoffset))
        .with_doc("utcoffset($self, /)\n--\n\nReturn self.tzinfo.utcoffset(self)."),
    MethodDef::method("tzname", NativeFn::NoArgs(time_tzname))
        .with_doc("tzname($self, /)\n--\n\nReturn self.tzinfo.tzname(self)."),
    MethodDef::method("dst", NativeFn::NoArgs(time_dst))
        .with_doc("dst($self, /)\n--\n\nReturn self.tzinfo.dst(self)."),
    MethodDef::method("replace", NativeFn::Keywords(time_replace)).with_doc(
        "replace($self, /, hour=unchanged, minute=unchanged, second=unchanged,\n        \
         microsecond=unchanged, tzinfo=unchanged, *, fold=unchanged)\n--\n\nReturn time with \
         new specified fields.",
    ),
    MethodDef::method("__replace__", NativeFn::Keywords(time_replace))
        .with_doc("__replace__($self, /, **changes)\n--\n\nThe same as replace()."),
    MethodDef::method("__reduce_ex__", NativeFn::OneArg(time_reduce_ex))
        .with_doc("__reduce_ex__($self, proto, /)\n--\n\n"),
    MethodDef::method("__reduce__", NativeFn::NoArgs(time_reduce))
        .with_doc("__reduce__($self, /)\n--\n\n"),
    MethodDef::getter("hour", hour),
    MethodDef::getter("minute", minute),
    MethodDef::getter("second", second),
    MethodDef::getter("microsecond", microsecond),
    MethodDef::getter("tzinfo", tzinfo),
    MethodDef::getter("fold", fold),
];
