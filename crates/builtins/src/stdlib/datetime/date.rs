//! `datetime.date` and `datetime.IsoCalendarDate` (`date_*` and `iso_calendar_date_*` of
//! `_datetimemodule.c`).

use objects::bytes::{self, Bytes};
use objects::{NativeFn, NativeSig, SigArg, SigEffects, SigRet, hashing};

use super::super::time::{self as clock, Round};
use super::*;

/// `date.__doc__`.
pub(super) const DOC: &str = "Concrete date type.";
/// `IsoCalendarDate.__doc__`.
pub(super) const ISOCALENDAR_DOC: &str = "The result of date.isocalendar() or \
     datetime.isocalendar()\n\nThis object may be accessed either as a tuple of\n  ((year, \
     week, weekday)\nor via the object attributes as named in the above tuple.";

/// The pickled `data` bytes of a `date`, `time` or `datetime` passed to its constructor:
/// `state` when it is a `bytes` of `size` bytes (or, from a Python 2 pickle, a `str` of
/// `size` Latin-1 characters) whose byte `at` passes `sane`; `None` for ordinary arguments.
pub(super) fn pickle_state(
    rt: &mut Rt,
    state: Value,
    size: usize,
    at: usize,
    sane: fn(u32) -> bool,
    kind: &str,
) -> PyResult<Option<Vec<u8>>> {
    if let Some(data) = Gc::<Bytes>::downcast(state) {
        let data = bytes::as_bytes(&data);
        return Ok((data.len() == size && sane(u32::from(data[at]))).then(|| data.to_vec()));
    }
    let Some(text) = Gc::<string::Str>::downcast(state) else {
        return Ok(None);
    };
    if string::len(text) != size || !sane(string::code_point_at(text, at)) {
        return Ok(None);
    }
    let mut data = Vec::with_capacity(size);
    for point in string::code_points(text) {
        let Ok(byte) = u8::try_from(point) else {
            let message = format!(
                "Failed to encode latin1 string when unpickling a {kind} object. \
                 pickle.load(data, encoding='latin1') is assumed."
            );
            return Err(rt.raise(Exc::ValueError, message));
        };
        data.push(byte);
    }
    Ok(Some(data))
}

/// `MONTH_IS_SANE`.
pub(super) const fn month_is_sane(month: u32) -> bool {
    month >= 1 && month <= 12
}

/// The `data` bytes of a date.
pub(super) fn date_bytes((year, month, day): (i32, i32, i32)) -> [u8; 4] {
    [(year >> 8) as u8, year as u8, month as u8, day as u8]
}

/// The date of `data` bytes.
pub(super) fn date_of_bytes(data: &[u8]) -> (i32, i32, i32) {
    (
        i32::from(data[0]) << 8 | i32::from(data[1]),
        i32::from(data[2]),
        i32::from(data[3]),
    )
}

static NEW_PARAMS: Params<3> = Params {
    name: Some("date"),
    names: ["year", "month", "day"],
    required: 3,
    positional: 3,
    keywords: true,
};

/// A clinic `int` argument.
fn c_int(rt: &mut Rt, value: Value) -> PyResult<i32> {
    clinic::c_int(rt, value, 0)
}

/// `date(year, month, day)`, or `date(state)` from a pickle.
fn date_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("__new__ receives a class");
    let keywords = Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len);
    if args.len() - keywords == 1
        && let Some(data) = pickle_state(rt, args[0], 4, 2, month_is_sane, "date")?
    {
        let (year, month, day) = date_of_bytes(&data);
        return alloc_date(rt, class, year, month, day);
    }
    let [year, month, day] = parse(rt, &NEW_PARAMS, args, names)?;
    let (year, month, day) = (c_int(rt, year)?, c_int(rt, month)?, c_int(rt, day)?);
    new_date(rt, class, year, month, day)
}

/// `date.fromtimestamp(timestamp)`: the local date.
fn date_fromtimestamp(rt: &mut Rt, class: Value, timestamp: Value) -> PyResult<Value> {
    let seconds = clock::object_to_time_t(rt, timestamp, Round::Floor)?;
    let tm = clock::broken_down(rt, seconds, true, false)?;
    new_date_subclass(rt, class, tm.year, tm.month, tm.day)
}

/// `date.today()`: `cls.fromtimestamp(time.time())`.
fn date_today(rt: &mut Rt, class: Value) -> PyResult<Value> {
    let time = module_attr(rt, "time", "time")?;
    let now = call::call(rt, time, &[], Value::NONE)?;
    call_method(rt, class, "fromtimestamp", &[now])
}

/// `date.fromordinal(ordinal)`.
fn date_fromordinal(rt: &mut Rt, class: Value, ordinal: Value) -> PyResult<Value> {
    let ordinal = c_int(rt, ordinal)?;
    if ordinal < 1 {
        return Err(rt.raise(Exc::ValueError, "ordinal must be >= 1"));
    }
    let (year, month, day) = ord_to_ymd(ordinal);
    new_date_subclass(rt, class, year, month, day)
}

static ISOCALENDAR_PARAMS: Params<3> = Params {
    name: Some("fromisocalendar"),
    names: ["year", "week", "day"],
    required: 3,
    positional: 3,
    keywords: true,
};

/// `date.fromisocalendar(year, week, day)`.
fn date_fromisocalendar(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [year, week, day] = parse(rt, &ISOCALENDAR_PARAMS, args, names)?;
    let (year, week, day) = (c_int(rt, year)?, c_int(rt, week)?, c_int(rt, day)?);
    let message = match iso_to_ymd(year, week, day) {
        Ok((year, month, day)) => return new_date_subclass(rt, class, year, month, day),
        Err(-4) => format!("year must be in {MINYEAR}..{MAXYEAR}, not {year}"),
        Err(-2) => format!("Invalid week: {week}"),
        Err(_) => format!("Invalid weekday: {day} (range is [1, 7])"),
    };
    Err(rt.raise(Exc::ValueError, message))
}

/// `cls.strptime(string, format)`: `_strptime._strptime_datetime_<kind>(cls, string, format)`.
pub(super) fn strptime(
    rt: &mut Rt,
    class: Value,
    args: &[Value],
    hook: &'static str,
) -> PyResult<Value> {
    if args.len() != 2 {
        let message = format!("strptime expected 2 arguments, got {}", args.len());
        return Err(rt.raise(Exc::TypeError, message));
    }
    let string = str_arg(rt, "strptime", 1, args[0])?;
    let format = str_arg(rt, "strptime", 2, args[1])?;
    let module = rt.import_module("_strptime")?;
    call_method(rt, module, hook, &[class, string, format])
}

fn date_strptime(rt: &mut Rt, class: Value, args: &[Value]) -> PyResult<Value> {
    strptime(rt, class, args, "_strptime_datetime_date")
}

/// The fields of a `date` (or `datetime`) receiver.
fn date_of(rt: &Rt, this: Value) -> (i32, i32, i32) {
    read_date(rt, this)
}

fn year(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(small(i64::from(date_of(rt, this).0)))
}
fn month(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(small(i64::from(date_of(rt, this).1)))
}
fn day(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(small(i64::from(date_of(rt, this).2)))
}

/// `date + timedelta` (`negate`: minus), as an instance of `type(date)`.
fn add_days(rt: &mut Rt, date: Value, delta: Delta, negate: bool) -> PyResult<Value> {
    let (year, month, day) = date_of(rt, date);
    let days = if negate {
        -i64::from(delta.days)
    } else {
        i64::from(delta.days)
    };
    let Some((year, month, day)) =
        normalize_date(i64::from(year), i64::from(month), i64::from(day) + days)
    else {
        return Err(rt.raise(Exc::OverflowError, RANGE_ERROR));
    };
    let class = rt.type_of(date).value(rt);
    new_date_subclass(rt, class, year, month, day)
}

/// `date_add(left, right)`.
fn add(rt: &mut Rt, left: Value, right: Value) -> PyResult<Value> {
    if is_a(rt, left, &DATETIME_TYPE) || is_a(rt, right, &DATETIME_TYPE) {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    if is_a(rt, left, &DATE_TYPE) {
        if is_a(rt, right, &TIMEDELTA_TYPE) {
            let delta = read_delta(rt, right);
            return add_days(rt, left, delta, false);
        }
    } else if is_a(rt, left, &TIMEDELTA_TYPE) {
        let delta = read_delta(rt, left);
        return add_days(rt, right, delta, false);
    }
    Ok(Value::NOT_IMPLEMENTED)
}

fn date_add(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    add(rt, this, other)
}
fn date_radd(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    add(rt, other, this)
}

/// `date_subtract(left, right)`.
fn subtract(rt: &mut Rt, left: Value, right: Value) -> PyResult<Value> {
    if is_a(rt, left, &DATETIME_TYPE) || is_a(rt, right, &DATETIME_TYPE) {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    if is_a(rt, left, &DATE_TYPE) {
        if is_a(rt, right, &DATE_TYPE) {
            let (ly, lm, ld) = date_of(rt, left);
            let (ry, rm, rd) = date_of(rt, right);
            let days = ymd_to_ord(ly, lm, ld) - ymd_to_ord(ry, rm, rd);
            return new_delta(rt, i64::from(days), 0, 0);
        }
        if is_a(rt, right, &TIMEDELTA_TYPE) {
            let delta = read_delta(rt, right);
            return add_days(rt, left, delta, true);
        }
    }
    Ok(Value::NOT_IMPLEMENTED)
}

fn date_sub(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    subtract(rt, this, other)
}
fn date_rsub(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    subtract(rt, other, this)
}

/// The date `isoformat` text.
fn iso_text((year, month, day): (i32, i32, i32)) -> String {
    format!("{year:04}-{month:02}-{day:02}")
}

fn date_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let (year, month, day) = date_of(rt, this);
    let text = format!("{}({year}, {month}, {day})", rt.type_name(this));
    string::from_str(rt, &text)
}

fn date_isoformat(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let text = iso_text(date_of(rt, this));
    string::from_str(rt, &text)
}

/// `date.__str__`: `self.isoformat()`.
fn date_str(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if is_exact(rt, this, &DATE_TYPE) {
        return date_isoformat(rt, this);
    }
    call_method(rt, this, "isoformat", &[])
}

fn date_ctime(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let date = date_of(rt, this);
    text::ctime(rt, date, Clock::MIDNIGHT)
}

/// `date.strftime(format)`: `time.strftime` over `self.timetuple()`.
fn date_strftime(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let format = text::strftime_format(rt, args, names)?;
    let timetuple = call_method(rt, this, "timetuple", &[])?;
    text::strftime(rt, this, format, timetuple, this)
}

fn date_format(rt: &mut Rt, this: Value, spec: Value) -> PyResult<Value> {
    text::format(rt, this, spec)
}

fn date_timetuple(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let date = date_of(rt, this);
    text::struct_time(rt, date, Clock::MIDNIGHT, -1)
}

/// `date.isocalendar()`.
fn date_isocalendar(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let (mut year, month, day) = date_of(rt, this);
    let today = ymd_to_ord(year, month, day);
    let mut monday = iso_week1_monday(year);
    let mut week = (today - monday).div_euclid(7);
    let mut weekday = (today - monday).rem_euclid(7);
    if week < 0 {
        year -= 1;
        monday = iso_week1_monday(year);
        week = (today - monday).div_euclid(7);
        weekday = (today - monday).rem_euclid(7);
    } else if week >= 52 && today >= iso_week1_monday(year + 1) {
        year += 1;
        week = 0;
    }
    let class = registered(rt, &ISOCALENDAR_TYPE);
    isocalendar(rt, class, year, week + 1, weekday + 1)
}

/// An `IsoCalendarDate` instance of `class`.
fn isocalendar(rt: &mut Rt, class: Gc<Type>, year: i32, week: i32, weekday: i32) -> PyResult<Value> {
    let result = tuple::new_with_type(rt, class, 3)?;
    for (index, field) in [year, week, weekday].into_iter().enumerate() {
        // SAFETY: the tuple is fresh and private until returned.
        unsafe { tuple::set_initial_item(rt, result, index, small(i64::from(field))) };
    }
    Ok(result.value(rt))
}

fn date_isoweekday(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(small(isoweekday_of(rt, this)))
}

fn isoweekday_of(rt: &Rt, this: Value) -> i64 {
    let (year, month, day) = date_of(rt, this);
    i64::from(weekday(year, month, day)) + 1
}

fn weekday_of(rt: &Rt, this: Value) -> i64 {
    let (year, month, day) = date_of(rt, this);
    i64::from(weekday(year, month, day))
}

fn ordinal_of(rt: &Rt, this: Value) -> i64 {
    let (year, month, day) = date_of(rt, this);
    i64::from(ymd_to_ord(year, month, day))
}

fn date_toordinal(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(small(ordinal_of(rt, this)))
}

fn date_weekday(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(small(weekday_of(rt, this)))
}

/// The typed entries of the field readers: a `date` receiver's immutable fields only.
macro_rules! field_sig {
    ($sig:ident, $entry:ident, $read:ident) => {
        extern "C" fn $entry(th: *mut abi::Thread, this: Value) -> i64 {
            // SAFETY: compiled code passes the running thread.
            let rt = unsafe { Rt::from_thread_ref(th) };
            $read(rt, this)
        }
        static $sig: NativeSig = NativeSig {
            entry: $entry as *const (),
            thread: true,
            args: &[SigArg::Value],
            ret: SigRet::I64,
            effects: SigEffects::PURE,
        };
    };
}
field_sig!(TOORDINAL_SIG, toordinal_typed, ordinal_of);
field_sig!(WEEKDAY_SIG, weekday_typed, weekday_of);
field_sig!(ISOWEEKDAY_SIG, isoweekday_typed, isoweekday_of);

static REPLACE_PARAMS: Params<3> = Params {
    name: Some("replace"),
    names: ["year", "month", "day"],
    required: 0,
    positional: 3,
    keywords: true,
};

/// `date.replace(year=unchanged, month=unchanged, day=unchanged)` (and `__replace__`).
fn date_replace(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [year, month, day] = parse(rt, &REPLACE_PARAMS, args, names)?;
    let (old_year, old_month, old_day) = date_of(rt, this);
    let year = clinic::c_int(rt, year, old_year)?;
    let month = clinic::c_int(rt, month, old_month)?;
    let day = clinic::c_int(rt, day, old_day)?;
    let class = rt.type_of(this).value(rt);
    new_date_subclass(rt, class, year, month, day)
}

/// `date_richcompare`: another date that is not a datetime, by fields.
fn compare(rt: &mut Rt, this: Value, other: Value, op: RichOp) -> PyResult<Value> {
    if !is_a(rt, other, &DATE_TYPE) || is_a(rt, other, &DATETIME_TYPE) {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    let mine = int_field(rt, this, layout::DATE);
    let theirs = int_field(rt, other, layout::DATE);
    Ok(compare_result(mine.cmp(&theirs), op))
}

fn date_eq(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, RichOp::Eq)
}
fn date_ne(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, RichOp::Ne)
}
fn date_lt(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, RichOp::Lt)
}
fn date_le(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, RichOp::Le)
}
fn date_gt(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, RichOp::Gt)
}
fn date_ge(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, RichOp::Ge)
}

/// `date_hash`: `Py_HashBuffer` of the `data` bytes, cached.
fn date_hash(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let cached = field(rt, this, layout::DATE_HASH);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    let hash = hashing::hash_bytes(rt, &date_bytes(date_of(rt, this)));
    let hash = int::from_i64(rt, hash)?;
    set_field(rt, this, layout::DATE_HASH, hash);
    Ok(hash)
}

/// `date.__reduce__()`: `(type(self), (data,))`.
fn date_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let data = bytes::from_bytes(rt, &date_bytes(date_of(rt, this)))?;
    let state = tuple::from_slice(rt, &[data])?;
    let class = rt.type_of(this).value(rt);
    tuple::from_slice(rt, &[class, state])
}

typed_binary!(ADD_SIG, add_typed, date_add, CALLING);
typed_binary!(SUB_SIG, sub_typed, date_sub, CALLING);
typed_binary!(EQ_SIG, eq_typed, date_eq, SigEffects::PURE);
typed_binary!(LT_SIG, lt_typed, date_lt, SigEffects::PURE);

/// The namespace of `date`.
pub(super) static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(date_new)),
    MethodDef::method("__repr__", NativeFn::NoArgs(date_repr)),
    MethodDef::method("__hash__", NativeFn::NoArgs(date_hash)),
    MethodDef::method("__str__", NativeFn::NoArgs(date_str)),
    MethodDef::method("__eq__", NativeFn::OneArg(date_eq)).with_sig(&EQ_SIG),
    MethodDef::method("__ne__", NativeFn::OneArg(date_ne)),
    MethodDef::method("__lt__", NativeFn::OneArg(date_lt)).with_sig(&LT_SIG),
    MethodDef::method("__le__", NativeFn::OneArg(date_le)),
    MethodDef::method("__gt__", NativeFn::OneArg(date_gt)),
    MethodDef::method("__ge__", NativeFn::OneArg(date_ge)),
    MethodDef::method("__add__", NativeFn::OneArg(date_add)).with_sig(&ADD_SIG),
    MethodDef::method("__radd__", NativeFn::OneArg(date_radd)),
    MethodDef::method("__sub__", NativeFn::OneArg(date_sub)).with_sig(&SUB_SIG),
    MethodDef::method("__rsub__", NativeFn::OneArg(date_rsub)),
    MethodDef::class_method("fromtimestamp", NativeFn::OneArg(date_fromtimestamp)).with_doc(
        "fromtimestamp($type, timestamp, /)\n--\n\nCreate a date from a POSIX timestamp.\n\n\
         The timestamp is a number, e.g. created via time.time(), that is\ninterpreted as \
         local time.",
    ),
    MethodDef::class_method("fromordinal", NativeFn::OneArg(date_fromordinal)).with_doc(
        "fromordinal($type, ordinal, /)\n--\n\nConstruct a date from a proleptic Gregorian \
         ordinal.\n\nJanuary 1 of year 1 is day 1.  Only the year, month and day are\nnon-zero \
         in the result.",
    ),
    MethodDef::class_method("fromisoformat", NativeFn::OneArg(iso::date_fromisoformat)).with_doc(
        "fromisoformat($type, string, /)\n--\n\nConstruct a date from a string in ISO 8601 \
         format.",
    ),
    MethodDef::class_method("fromisocalendar", NativeFn::Keywords(date_fromisocalendar))
        .with_doc(
            "fromisocalendar($type, /, year, week, day)\n--\n\nConstruct a date from the ISO \
             year, week number and weekday.\n\nThis is the inverse of the date.isocalendar() \
             function.",
        ),
    MethodDef::class_method(
        "strptime",
        NativeFn::Positional {
            min: 0,
            max: NativeFn::VARARGS,
            f: date_strptime,
        },
    )
    .with_doc(
        "strptime($type, string, format, /)\n--\n\nParse string according to the given date \
         format (like time.strptime()).\n\nFor a list of supported format codes, see the \
         documentation:\n    https://docs.python.org/3/library/datetime.html#format-codes",
    ),
    MethodDef::class_method("today", NativeFn::NoArgs(date_today)).with_doc(
        "today($type, /)\n--\n\nCurrent date or datetime.\n\nEquivalent to \
         fromtimestamp(time.time()).",
    ),
    MethodDef::method("ctime", NativeFn::NoArgs(date_ctime))
        .with_doc("ctime($self, /)\n--\n\nReturn ctime() style string."),
    MethodDef::method("strftime", NativeFn::Keywords(date_strftime)).with_doc(
        "strftime($self, /, format)\n--\n\nFormat using strftime().\n\nExample: \"%d/%m/%Y, \
         %H:%M:%S\".\n\nFor a list of supported format codes, see the documentation:\n    \
         https://docs.python.org/3/library/datetime.html#format-codes",
    ),
    MethodDef::method("__format__", NativeFn::OneArg(date_format))
        .with_doc("__format__($self, format, /)\n--\n\nFormats self with strftime."),
    MethodDef::method("timetuple", NativeFn::NoArgs(date_timetuple))
        .with_doc("timetuple($self, /)\n--\n\nReturn time tuple, compatible with time.localtime()."),
    MethodDef::method("isocalendar", NativeFn::NoArgs(date_isocalendar)).with_doc(
        "isocalendar($self, /)\n--\n\nReturn a named tuple containing ISO year, week number, \
         and weekday.",
    ),
    MethodDef::method("isoformat", NativeFn::NoArgs(date_isoformat))
        .with_doc("isoformat($self, /)\n--\n\nReturn string in ISO 8601 format, YYYY-MM-DD."),
    MethodDef::method("isoweekday", NativeFn::NoArgs(date_isoweekday))
        .with_sig(&ISOWEEKDAY_SIG)
        .with_doc(
            "isoweekday($self, /)\n--\n\nReturn the day of the week represented by the \
             date.\nMonday == 1 ... Sunday == 7",
        ),
    MethodDef::method("toordinal", NativeFn::NoArgs(date_toordinal))
        .with_sig(&TOORDINAL_SIG)
        .with_doc(
            "toordinal($self, /)\n--\n\nReturn proleptic Gregorian ordinal.  January 1 of \
             year 1 is day 1.",
        ),
    MethodDef::method("weekday", NativeFn::NoArgs(date_weekday))
        .with_sig(&WEEKDAY_SIG)
        .with_doc(
            "weekday($self, /)\n--\n\nReturn the day of the week represented by the \
             date.\nMonday == 0 ... Sunday == 6",
        ),
    MethodDef::method("replace", NativeFn::Keywords(date_replace)).with_doc(
        "replace($self, /, year=unchanged, month=unchanged, day=unchanged)\n--\n\nReturn date \
         with new specified fields.",
    ),
    MethodDef::method("__replace__", NativeFn::Keywords(date_replace))
        .with_doc("__replace__($self, /, **changes)\n--\n\nThe same as replace()."),
    MethodDef::method("__reduce__", NativeFn::NoArgs(date_reduce))
        .with_doc("__reduce__($self, /)\n--\n\n__reduce__() -> (cls, state)"),
    MethodDef::getter("year", year),
    MethodDef::getter("month", month),
    MethodDef::getter("day", day),
];

static ISOCALENDAR_NEW_PARAMS: Params<3> = Params {
    name: Some("IsoCalendarDate"),
    names: ["year", "week", "weekday"],
    required: 3,
    positional: 3,
    keywords: true,
};

/// `IsoCalendarDate(year, week, weekday)`.
fn isocalendar_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [year, week, weekday] = parse(rt, &ISOCALENDAR_NEW_PARAMS, args, names)?;
    let (year, week, weekday) = (c_int(rt, year)?, c_int(rt, week)?, c_int(rt, weekday)?);
    let class = Gc::<Type>::downcast(class).expect("__new__ receives a class");
    isocalendar(rt, class, year, week, weekday)
}

/// Item `index` of an `IsoCalendarDate`.
fn item(this: Value, index: usize) -> Value {
    tuple::item(
        Gc::<tuple::Tuple>::downcast(this).expect("IsoCalendarDate is a tuple"),
        index,
    )
}

fn isocalendar_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let mut parts = Vec::with_capacity(3);
    for index in 0..3 {
        let shown = objects::repr::to_str(rt, item(this, index))?;
        parts.push(Gc::<string::Str>::downcast(shown).map_or_else(String::new, |s| s.to_string()));
    }
    let text = format!(
        "{}(year={}, week={}, weekday={})",
        rt.type_name(this),
        parts[0],
        parts[1],
        parts[2]
    );
    string::from_str(rt, &text)
}

/// `IsoCalendarDate.__reduce__()`: `(tuple, ((year, week, weekday),))`.
fn isocalendar_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let items = [item(this, 0), item(this, 1), item(this, 2)];
    let plain = tuple::from_slice(rt, &items)?;
    let args = tuple::from_slice(rt, &[plain])?;
    let tuple_type = rt.ty(BuiltinType::Tuple).value(rt);
    tuple::from_slice(rt, &[tuple_type, args])
}

fn isocalendar_year(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(item(this, 0))
}
fn isocalendar_week(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(item(this, 1))
}
fn isocalendar_weekday(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(item(this, 2))
}

/// The namespace of `IsoCalendarDate`.
pub(super) static ISOCALENDAR_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(isocalendar_new)),
    MethodDef::method("__repr__", NativeFn::NoArgs(isocalendar_repr)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(isocalendar_reduce))
        .with_doc("__reduce__($self, /)\n--\n\n__reduce__() -> (cls, state)"),
    MethodDef::getter("year", isocalendar_year),
    MethodDef::getter("week", isocalendar_week),
    MethodDef::getter("weekday", isocalendar_weekday),
];
