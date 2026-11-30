//! `datetime.tzinfo`, `datetime.timezone` and the protocol calls the other types make into
//! a tzinfo (`call_tzinfo_method`, `call_tzname` of `_datetimemodule.c`).

use objects::{NativeFn, attribute};

use super::*;

/// `tzinfo.__doc__`.
pub(super) const TZINFO_DOC: &str = "Abstract base class for time zone info objects.\n\n\
     Subclasses must override the tzname(), utcoffset() and dst() methods.";
/// `timezone.__doc__`.
pub(super) const TIMEZONE_DOC: &str = "Fixed offset from UTC implementation of tzinfo.";

const OFFSET_RANGE: &str = "offset must be a timedelta strictly between -timedelta(hours=24) \
     and timedelta(hours=24), not ";

/// True for an offset outside `(-24h, 24h)`.
const fn out_of_range(offset: Delta) -> bool {
    (offset.days == -1 && offset.seconds == 0 && offset.us < 1)
        || offset.days < -1
        || offset.days >= 1
}

/// The range `ValueError` for `offset`.
fn range_error(rt: &mut Rt, offset: Value) -> objects::Raised {
    match objects::repr::repr(rt, offset) {
        Ok(shown) => {
            let shown =
                Gc::<string::Str>::downcast(shown).map_or_else(String::new, |text| text.to_string());
            rt.raise(Exc::ValueError, format!("{OFFSET_RANGE}{shown}"))
        }
        Err(raised) => raised,
    }
}

/// `call_utcoffset` (`dst` false) or `call_dst`: `tzinfo.<name>(arg)` checked to be `None`
/// or a timedelta strictly within a day. A `timezone` answers from its field, as its
/// methods would.
pub(super) fn call_offset(rt: &mut Rt, tzinfo: Value, arg: Value, dst: bool) -> PyResult<Value> {
    if tzinfo.is_none() {
        return Ok(Value::NONE);
    }
    if is_exact(rt, tzinfo, &TIMEZONE_TYPE) {
        return Ok(if dst {
            Value::NONE
        } else {
            field(rt, tzinfo, layout::ZONE_OFFSET)
        });
    }
    let name = if dst { "dst" } else { "utcoffset" };
    let offset = call_method(rt, tzinfo, name, &[arg])?;
    if offset.is_none() {
        return Ok(offset);
    }
    if !is_a(rt, offset, &TIMEDELTA_TYPE) {
        let message = format!(
            "tzinfo.{name}() must return None or timedelta, not '{}'",
            rt.type_name(offset)
        );
        return Err(rt.raise(Exc::TypeError, message));
    }
    if out_of_range(read_delta(rt, offset)) {
        return Err(range_error(rt, offset));
    }
    Ok(offset)
}

/// `call_tzname`: `tzinfo.tzname(arg)`, `None` or a `str`.
pub(super) fn call_tzname(rt: &mut Rt, tzinfo: Value, arg: Value) -> PyResult<Value> {
    if tzinfo.is_none() {
        return Ok(Value::NONE);
    }
    let name = if is_exact(rt, tzinfo, &TIMEZONE_TYPE) {
        zone_str(rt, tzinfo)?
    } else {
        call_method(rt, tzinfo, "tzname", &[arg])?
    };
    if name.is_none() || Gc::<string::Str>::downcast(name).is_some() {
        return Ok(name);
    }
    let message = format!(
        "tzinfo.tzname() must return None or a string, not '{}'",
        rt.type_name(name)
    );
    Err(rt.raise(Exc::TypeError, message))
}

/// `create_timezone`: a `timezone` over the timedelta `offset` with `name` (`None` for none),
/// `timezone.utc` for a zero offset without a name.
fn create(rt: &mut Rt, offset: Value, name: Value) -> PyResult<Value> {
    if name.is_none() && offset == field(rt, utc(rt), layout::ZONE_OFFSET) {
        return Ok(utc(rt));
    }
    let class = registered(rt, &TIMEZONE_TYPE);
    let zone = allocate(rt, class)?;
    set_field(rt, zone, layout::ZONE_OFFSET, offset);
    set_field(rt, zone, layout::ZONE_NAME, name);
    Ok(zone)
}

/// `new_timezone`: `timezone.utc` for a zero offset without a name, else a checked zone.
pub(super) fn new_timezone(rt: &mut Rt, offset: Value, name: Value) -> PyResult<Value> {
    let delta = read_delta(rt, offset);
    if name.is_none() && delta.is_zero() {
        return Ok(utc(rt));
    }
    if out_of_range(delta) {
        return Err(range_error(rt, offset));
    }
    create(rt, offset, name)
}

/// `create_timezone_from_delta`: `timezone.min` and `timezone.max`, unchecked.
pub(super) fn fixed(rt: &mut Rt, days: i64, seconds: i64) -> PyResult<Value> {
    let offset = new_delta(rt, days, seconds, 0)?;
    create(rt, offset, Value::NONE)
}

fn tzinfo_new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("__new__ receives a class");
    allocate(rt, class)
}

/// `tzinfo_nogo`.
fn must_implement(rt: &mut Rt, method: &str) -> objects::Raised {
    rt.raise(
        Exc::NotImplementedError,
        format!("a tzinfo subclass must implement {method}()"),
    )
}

fn tzinfo_tzname(rt: &mut Rt, _: Value, _: Value) -> PyResult<Value> {
    Err(must_implement(rt, "tzname"))
}
fn tzinfo_utcoffset(rt: &mut Rt, _: Value, _: Value) -> PyResult<Value> {
    Err(must_implement(rt, "utcoffset"))
}
fn tzinfo_dst(rt: &mut Rt, _: Value, _: Value) -> PyResult<Value> {
    Err(must_implement(rt, "dst"))
}

/// The checks `fromutc` starts with: a `datetime` whose tzinfo is `this`.
fn check_fromutc(rt: &mut Rt, this: Value, dt: Value) -> PyResult<()> {
    if !is_a(rt, dt, &DATETIME_TYPE) {
        return Err(rt.raise(Exc::TypeError, "fromutc: argument must be a datetime"));
    }
    if datetime_tzinfo(rt, dt) != this {
        return Err(rt.raise(Exc::ValueError, "fromutc: dt.tzinfo is not self"));
    }
    Ok(())
}

/// `tzinfo.fromutc(dt)`: the standard local-time conversion through `utcoffset` and `dst`.
fn tzinfo_fromutc(rt: &mut Rt, this: Value, dt: Value) -> PyResult<Value> {
    check_fromutc(rt, this, dt)?;
    let offset = moment::utcoffset(rt, dt)?;
    if offset.is_none() {
        return Err(rt.raise(
            Exc::ValueError,
            "fromutc: non-None utcoffset() result required",
        ));
    }
    let dst = moment::dst(rt, dt)?;
    if dst.is_none() {
        return Err(rt.raise(Exc::ValueError, "fromutc: non-None dst() result required"));
    }
    let (offset, dst) = (read_delta(rt, offset), read_delta(rt, dst));
    let result = moment::add_delta(rt, dt, difference(offset, dst), 1)?;
    let tzinfo = datetime_tzinfo(rt, dt);
    let dst = call_offset(rt, tzinfo, result, true)?;
    if dst.is_none() {
        return Err(rt.raise(
            Exc::ValueError,
            "fromutc: tz.dst() gave inconsistent results; cannot convert",
        ));
    }
    let dst = read_delta(rt, dst);
    if dst.is_zero() {
        return Ok(result);
    }
    moment::add_delta(rt, result, dst, 1)
}

/// `offset - dst`, normalized (`delta_subtract`; both are within a day, so no overflow).
fn difference(offset: Delta, dst: Delta) -> Delta {
    let us = offset.total_us() - dst.total_us();
    let seconds = us.div_euclid(1_000_000);
    Delta {
        days: seconds.div_euclid(86_400) as i32,
        seconds: seconds.rem_euclid(86_400) as i32,
        us: us.rem_euclid(1_000_000) as i32,
    }
}

/// `tzinfo.__reduce__()`: `(type(self), self.__getinitargs__() or (), state)`.
fn tzinfo_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let key = intern::intern_static(rt, "__getinitargs__")?;
    let args = match attribute::getattr_opt(rt, this, key)? {
        Some(getinitargs) => call::call(rt, getinitargs, &[], Value::NONE)?,
        None => rt.shared().consts.empty_tuple,
    };
    let state = instance::getstate(rt, this)?;
    let class = rt.type_of(this).value(rt);
    tuple::from_slice(rt, &[class, args, state])
}

/// The namespace of `tzinfo`.
pub(super) static TZINFO_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(tzinfo_new)),
    MethodDef::method("tzname", NativeFn::OneArg(tzinfo_tzname))
        .with_doc("tzname($self, object, /)\n--\n\ndatetime -> string name of time zone."),
    MethodDef::method("utcoffset", NativeFn::OneArg(tzinfo_utcoffset)).with_doc(
        "utcoffset($self, object, /)\n--\n\ndatetime -> timedelta showing offset from UTC, \
         negative values indicating West of UTC",
    ),
    MethodDef::method("dst", NativeFn::OneArg(tzinfo_dst)).with_doc(
        "dst($self, object, /)\n--\n\ndatetime -> DST offset as timedelta positive east of UTC.",
    ),
    MethodDef::method("fromutc", NativeFn::OneArg(tzinfo_fromutc))
        .with_doc("fromutc($self, object, /)\n--\n\ndatetime in UTC -> datetime in local time."),
    MethodDef::method("__reduce__", NativeFn::NoArgs(tzinfo_reduce))
        .with_doc("__reduce__($self, /)\n--\n\n-> (cls, state)"),
];

static TIMEZONE_PARAMS: Params<2> = Params {
    name: Some("timezone"),
    names: ["offset", "name"],
    required: 1,
    positional: 2,
    keywords: true,
};

/// `timezone(offset, name=<unrepresentable>)`.
fn timezone_new(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [offset, name] = parse(rt, &TIMEZONE_PARAMS, args, names)?;
    if !is_a(rt, offset, &TIMEDELTA_TYPE) {
        let message = format!(
            "timezone() argument 'offset' must be datetime.timedelta, not {}",
            clinic::argument_type(rt, offset)
        );
        return Err(rt.raise(Exc::TypeError, message));
    }
    let name = if name.is_missing() {
        Value::NONE
    } else if Gc::<string::Str>::downcast(name).is_some() {
        name
    } else {
        let message = format!(
            "timezone() argument 'name' must be str, not {}",
            clinic::argument_type(rt, name)
        );
        return Err(rt.raise(Exc::TypeError, message));
    };
    new_timezone(rt, offset, name)
}

/// `timezone_richcompare`: equal offsets; `NotImplemented` for orderings and other types.
fn zone_compare(rt: &mut Rt, this: Value, other: Value, op: RichOp) -> PyResult<Value> {
    if !matches!(op, RichOp::Eq | RichOp::Ne) || !is_a(rt, other, &TIMEZONE_TYPE) {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    let mine = read_delta(rt, field(rt, this, layout::ZONE_OFFSET));
    let theirs = read_delta(rt, field(rt, other, layout::ZONE_OFFSET));
    Ok(compare_result(mine.cmp(&theirs), op))
}

fn zone_eq(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    zone_compare(rt, this, other, RichOp::Eq)
}
fn zone_ne(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    zone_compare(rt, this, other, RichOp::Ne)
}
fn zone_unordered(_: &mut Rt, _: Value, _: Value) -> PyResult<Value> {
    Ok(Value::NOT_IMPLEMENTED)
}

fn zone_hash(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let offset = field(rt, this, layout::ZONE_OFFSET);
    let hash = delta::hash(rt, offset)?;
    int::from_i64(rt, hash)
}

/// `_timezone_check_argument`.
fn check_argument(rt: &mut Rt, dt: Value, method: &str) -> PyResult<()> {
    if dt.is_none() || is_a(rt, dt, &DATETIME_TYPE) {
        return Ok(());
    }
    let message = format!(
        "{method}(dt) argument must be a datetime instance or None, not {}",
        rt.type_name(dt)
    );
    Err(rt.raise(Exc::TypeError, message))
}

fn zone_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let type_name = rt.type_name(this).to_string();
    if this == utc(rt) {
        return string::from_str(rt, &format!("{type_name}.utc"));
    }
    let offset = objects::repr::repr(rt, field(rt, this, layout::ZONE_OFFSET))?;
    let offset = Gc::<string::Str>::downcast(offset).expect("repr is a str");
    let name = field(rt, this, layout::ZONE_NAME);
    let mut points: Vec<u32> = type_name.chars().map(u32::from).collect();
    points.push(u32::from('('));
    points.extend(string::code_points(offset));
    if !name.is_none() {
        let name = objects::repr::repr(rt, name)?;
        let name = Gc::<string::Str>::downcast(name).expect("repr is a str");
        points.extend(", ".chars().map(u32::from));
        points.extend(string::code_points(name));
    }
    points.push(u32::from(')'));
    string::from_code_points(rt, &points)
}

/// `UTC±HH:MM[:SS[.ffffff]]` for a nonzero offset.
pub(super) fn offset_text(offset: Delta, sep: &str) -> String {
    let (sign, offset) = if offset.days < 0 {
        let us = -offset.total_us();
        let seconds = (us / 1_000_000) as i32;
        (
            '-',
            Delta {
                days: 0,
                seconds,
                us: (us % 1_000_000) as i32,
            },
        )
    } else {
        ('+', offset)
    };
    let (minutes, seconds) = (offset.seconds / 60, offset.seconds % 60);
    let (hours, minutes) = (minutes / 60, minutes % 60);
    if offset.us != 0 {
        format!(
            "{sign}{hours:02}{sep}{minutes:02}{sep}{seconds:02}.{:06}",
            offset.us
        )
    } else if seconds != 0 {
        format!("{sign}{hours:02}{sep}{minutes:02}{sep}{seconds:02}")
    } else {
        format!("{sign}{hours:02}{sep}{minutes:02}")
    }
}

/// `timezone_str`.
fn zone_str(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let name = field(rt, this, layout::ZONE_NAME);
    if !name.is_none() {
        return Ok(name);
    }
    let offset = read_delta(rt, field(rt, this, layout::ZONE_OFFSET));
    if this == utc(rt) || offset.is_zero() {
        return string::from_str(rt, "UTC");
    }
    let text = format!("UTC{}", offset_text(offset, ":"));
    string::from_str(rt, &text)
}

fn zone_tzname(rt: &mut Rt, this: Value, dt: Value) -> PyResult<Value> {
    check_argument(rt, dt, "tzname")?;
    zone_str(rt, this)
}

fn zone_utcoffset(rt: &mut Rt, this: Value, dt: Value) -> PyResult<Value> {
    check_argument(rt, dt, "utcoffset")?;
    Ok(field(rt, this, layout::ZONE_OFFSET))
}

fn zone_dst(rt: &mut Rt, _: Value, dt: Value) -> PyResult<Value> {
    check_argument(rt, dt, "dst")?;
    Ok(Value::NONE)
}

/// `timezone.fromutc(dt)`: `dt` plus the fixed offset.
fn zone_fromutc(rt: &mut Rt, this: Value, dt: Value) -> PyResult<Value> {
    check_fromutc(rt, this, dt)?;
    let offset = read_delta(rt, field(rt, this, layout::ZONE_OFFSET));
    moment::add_delta(rt, dt, offset, 1)
}

fn zone_getinitargs(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let offset = field(rt, this, layout::ZONE_OFFSET);
    let name = field(rt, this, layout::ZONE_NAME);
    if name.is_none() {
        tuple::from_slice(rt, &[offset])
    } else {
        tuple::from_slice(rt, &[offset, name])
    }
}

/// The namespace of `timezone`.
pub(super) static TIMEZONE_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(timezone_new)),
    MethodDef::method("__repr__", NativeFn::NoArgs(zone_repr)),
    MethodDef::method("__str__", NativeFn::NoArgs(zone_str)),
    MethodDef::method("__hash__", NativeFn::NoArgs(zone_hash)),
    MethodDef::method("__eq__", NativeFn::OneArg(zone_eq)),
    MethodDef::method("__ne__", NativeFn::OneArg(zone_ne)),
    MethodDef::method("__lt__", NativeFn::OneArg(zone_unordered)),
    MethodDef::method("__le__", NativeFn::OneArg(zone_unordered)),
    MethodDef::method("__gt__", NativeFn::OneArg(zone_unordered)),
    MethodDef::method("__ge__", NativeFn::OneArg(zone_unordered)),
    MethodDef::method("tzname", NativeFn::OneArg(zone_tzname)).with_doc(
        "tzname($self, object, /)\n--\n\nIf name is specified when timezone is created, \
         returns the name.  Otherwise returns offset as 'UTC(+|-)HH:MM'.",
    ),
    MethodDef::method("utcoffset", NativeFn::OneArg(zone_utcoffset))
        .with_doc("utcoffset($self, object, /)\n--\n\nReturn fixed offset."),
    MethodDef::method("dst", NativeFn::OneArg(zone_dst))
        .with_doc("dst($self, object, /)\n--\n\nReturn None."),
    MethodDef::method("fromutc", NativeFn::OneArg(zone_fromutc))
        .with_doc("fromutc($self, object, /)\n--\n\ndatetime in UTC -> datetime in local time."),
    MethodDef::method("__getinitargs__", NativeFn::NoArgs(zone_getinitargs))
        .with_doc("__getinitargs__($self, /)\n--\n\npickle support"),
];
