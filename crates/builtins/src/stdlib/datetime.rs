//! Native `_datetime`: CPython's C accelerator (`Modules/_datetimemodule.c`) in Rust.
//!
//! `date`, `time`, `datetime`, `timedelta`, `tzinfo` and `timezone` are static types whose
//! state lives in leading instance fields packed as immediate ints, as CPython packs its
//! `data` bytes (`capi::datetime_fields`): subclasses append their own fields, so a Python
//! subclass may use any attribute name (pandas' `_Timestamp._year`), and the datetime C API
//! reads the same fields. Each method follows its C function: protocol calls into Python
//! (`tzinfo.utcoffset`, `self.isoformat()` in `__str__`, `self.timetuple()` in `strftime`,
//! `time.strftime`, a subclass's constructor for results of a subclass) happen where and in
//! the order the C code makes them; an exact `date`, `time`, `datetime` or `timedelta` result
//! is allocated directly. `_pydatetime` stays importable and separate, as in CPython.
//!
//! `datetime.IsoCalendarDate` is a `tuple` subtype; `timezone.utc` and `timedelta(0)` are
//! per-interpreter singletons.

use abi::{ObjKind, Value};
use capi::datetime_fields as layout;
use objects::number::BinOp;
use objects::{
    BuiltinType, Exc, Fields, Gc, InstanceLayout, MethodDef, PyResult, RichOp, Rt, Type, TypeFlags, call,
    compare, dict, instance, int, intern, mro, number, string, tuple, typeops,
};
use vm::{StateKey, TypeKey, VmThread};

use super::clinic;

/// Registry identity of `datetime.timezone`.
pub static TIMEZONE_TYPE: TypeKey = TypeKey::new("_datetime.timezone");
/// Registry identity of `datetime.timedelta`.
pub static TIMEDELTA_TYPE: TypeKey = TypeKey::new("_datetime.timedelta");
/// Registry identity of `datetime.date`.
static DATE_TYPE: TypeKey = TypeKey::new("_datetime.date");
/// Registry identity of `datetime.time`.
static TIME_TYPE: TypeKey = TypeKey::new("_datetime.time");
/// Registry identity of `datetime.datetime`.
static DATETIME_TYPE: TypeKey = TypeKey::new("_datetime.datetime");
/// Registry identity of `datetime.tzinfo`.
static TZINFO_TYPE: TypeKey = TypeKey::new("_datetime.tzinfo");
/// Registry identity of `datetime.IsoCalendarDate`.
static ISOCALENDAR_TYPE: TypeKey = TypeKey::new("_datetime.IsoCalendarDate");

/// `timezone.utc` (`datetime.UTC`), allocated once per interpreter with the types.
static UTC: StateKey = StateKey::new("_datetime.utc");
/// `timedelta(0)`: what every exact zero `timedelta` result is, as in CPython.
static ZERO_DELTA: StateKey = StateKey::new("_datetime.zero_delta");
/// `datetime(1970, 1, 1, tzinfo=timezone.utc)`, which `datetime.timestamp` subtracts.
static EPOCH: StateKey = StateKey::new("_datetime.epoch");

/// The effects of a typed entry that may construct a subclass or call a tzinfo: anything.
const CALLING: objects::SigEffects = objects::SigEffects::CALLBACKS
    .union(objects::SigEffects::ALLOCATES)
    .union(objects::SigEffects::THROWS);

/// A typed entry (ADR 0184) `$entry(thread, self, other) -> Value` over the boxed binary
/// special method `$body`, and its signature `$sig` with `$effects`; an exception leaves
/// `Value::ERR` with the exception pending.
macro_rules! typed_binary {
    ($sig:ident, $entry:ident, $body:path, $effects:expr) => {
        extern "C" fn $entry(th: *mut abi::Thread, this: Value, other: Value) -> Value {
            // SAFETY: compiled code passes the running thread, with its state published.
            let rt = unsafe { Rt::from_thread(th) };
            $body(rt, this, other).unwrap_or(Value::ERR)
        }
        static $sig: objects::NativeSig = objects::NativeSig {
            entry: $entry as *const (),
            thread: true,
            args: &[objects::SigArg::Value, objects::SigArg::Value],
            ret: objects::SigRet::Value,
            effects: $effects,
        };
    };
}

// After `typed_binary`, which macro scoping makes visible to the submodules only from here.
mod date;
mod delta;
mod iso;
mod moment;
mod text;
mod timeofday;
mod zone;

const MINYEAR: i32 = 1;
const MAXYEAR: i32 = 9999;
/// The ordinal of 9999-12-31.
const MAX_ORDINAL: i64 = 3_652_059;
/// The largest magnitude of `timedelta.days`.
const MAX_DELTA_DAYS: i64 = 999_999_999;
/// The proleptic Gregorian ordinal of 1970-01-01.
const EPOCH_ORDINAL: i64 = 719_163;
/// Seconds from 0001-01-01 (ordinal 1 at second 86400) to the POSIX epoch, as
/// `utc_to_seconds` counts them.
const EPOCH_SECONDS: i64 = EPOCH_ORDINAL * 86_400;
/// The widest UTC offset change in the IANA database (`max_fold_seconds`).
const MAX_FOLD_SECONDS: i64 = 86_400;
const RANGE_ERROR: &str = "date value out of range";
const C_INT_OVERFLOW: &str = "Python int too large to convert to C int";

/// `_days_in_month` of `_datetimemodule.c`, indexed by month.
const DAYS_IN_MONTH: [i32; 13] = [0, 31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
/// `_days_before_month` of `_datetimemodule.c`, indexed by month.
const DAYS_BEFORE_MONTH: [i32; 13] = [0, 0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
/// Days in 4, 100 and 400 Gregorian years.
const DI4Y: i32 = 1461;
const DI100Y: i32 = 36524;
const DI400Y: i32 = 146_097;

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

/// Days in `year` before the first of `month`.
const fn days_before_month(year: i32, month: i32) -> i32 {
    DAYS_BEFORE_MONTH[month as usize] + (month > 2 && is_leap(year)) as i32
}

const fn ymd_to_ord(year: i32, month: i32, day: i32) -> i32 {
    let y = year - 1;
    y * 365 + y / 4 - y / 100 + y / 400 + days_before_month(year, month) + day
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

/// The day of the week, Monday 0.
const fn weekday(year: i32, month: i32, day: i32) -> i32 {
    (ymd_to_ord(year, month, day) + 6) % 7
}

/// The ordinal of the Monday of ISO week 1 of `year`.
const fn iso_week1_monday(year: i32) -> i32 {
    let first_day = ymd_to_ord(year, 1, 1);
    let first_weekday = (first_day + 6) % 7;
    let mut week1_monday = first_day - first_weekday;
    if first_weekday > 3 {
        week1_monday += 7;
    }
    week1_monday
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
    Ok(ord_to_ymd(
        iso_week1_monday(iso_year) + (iso_week - 1) * 7 + iso_day - 1,
    ))
}

/// The time of day of a `time` or `datetime`, as CPython's `data` bytes and `fold` hold it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Clock {
    hour: i32,
    minute: i32,
    second: i32,
    us: i32,
    fold: i32,
}

impl Clock {
    const MIDNIGHT: Self = Self {
        hour: 0,
        minute: 0,
        second: 0,
        us: 0,
        fold: 0,
    };

    const fn unpack(packed: i64) -> Self {
        let (hour, minute, second, us, fold) = layout::unpack_time(packed);
        Self {
            hour,
            minute,
            second,
            us,
            fold,
        }
    }

    const fn pack(self) -> i64 {
        layout::pack_time(self.hour, self.minute, self.second, self.us, self.fold)
    }

    /// Seconds since midnight.
    const fn seconds(self) -> i32 {
        self.hour * 3600 + self.minute * 60 + self.second
    }
}

/// A `timedelta`'s normalized fields.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
struct Delta {
    days: i32,
    seconds: i32,
    us: i32,
}

impl Delta {
    /// `(days * 86400 + seconds) * 10**6 + microseconds`.
    const fn total_us(self) -> i128 {
        (self.days as i128 * 86_400 + self.seconds as i128) * 1_000_000 + self.us as i128
    }

    const fn is_zero(self) -> bool {
        self.days == 0 && self.seconds == 0 && self.us == 0
    }
}

/// The running interpreter's registered `key`.
fn registered(rt: &Rt, key: &'static TypeKey) -> Gc<Type> {
    // SAFETY: builtins native functions run on their enclosing VmThread runtime.
    unsafe { VmThread::from_rt_ref(rt) }
        .registered_type(key)
        .expect("_datetime registers its types")
}

/// True when `value` is an instance of the registered `key` or of a subclass.
fn is_a(rt: &Rt, value: Value, key: &'static TypeKey) -> bool {
    let ty = rt.type_of(value);
    let base = registered(rt, key);
    ty == base || mro::is_subtype(ty, base)
}

/// True when `value` is exactly an instance of the registered `key`.
fn is_exact(rt: &Rt, value: Value, key: &'static TypeKey) -> bool {
    rt.type_of(value) == registered(rt, key)
}

/// A per-interpreter singleton of `init`.
fn singleton(rt: &Rt, key: &'static StateKey) -> Value {
    // SAFETY: as in `registered`.
    unsafe { VmThread::from_rt_ref(rt) }.state(key)
}

/// `timezone.utc`.
fn utc(rt: &Rt) -> Value {
    singleton(rt, &UTC)
}

/// The trailing fields of a datetime object (`capi::datetime_fields`): looked up once by a
/// caller that reads or writes several.
fn object_fields(rt: &Rt, object: Value) -> Fields {
    rt.fields(object).expect("datetime objects have fields")
}

/// Field `index` of a datetime object (`capi::datetime_fields`).
fn field(rt: &Rt, object: Value, index: usize) -> Value {
    object_fields(rt, object).get(index)
}

/// Stores field `index` of a datetime object.
fn set_field(rt: &Rt, object: Value, index: usize, value: Value) {
    rt.fields(object)
        .expect("datetime objects have fields")
        .set(rt, index, value);
}

/// An integer field (always an immediate int).
fn int_field(rt: &Rt, object: Value, index: usize) -> i64 {
    field(rt, object, index).as_int()
}

/// An immediate int.
fn small(value: i64) -> Value {
    Value::int(value).expect("datetime fields are immediate ints")
}

/// The year, month and day of a `date` or `datetime`.
fn read_date(rt: &Rt, object: Value) -> (i32, i32, i32) {
    layout::unpack_date(int_field(rt, object, layout::DATE))
}

/// The time of a `datetime`.
fn read_datetime_clock(rt: &Rt, object: Value) -> Clock {
    Clock::unpack(int_field(rt, object, layout::DATETIME_TIME))
}

/// The tzinfo of a `datetime` (`None` when naive).
fn datetime_tzinfo(rt: &Rt, object: Value) -> Value {
    field(rt, object, layout::DATETIME_TZINFO)
}

/// The time of a `time`.
fn read_time_clock(rt: &Rt, object: Value) -> Clock {
    Clock::unpack(int_field(rt, object, layout::TIME))
}

/// The tzinfo of a `time` (`None` when naive).
fn time_tzinfo(rt: &Rt, object: Value) -> Value {
    field(rt, object, layout::TIME_TZINFO)
}

/// The fields of a `timedelta`.
fn read_delta(rt: &Rt, object: Value) -> Delta {
    let fields = object_fields(rt, object);
    Delta {
        days: fields.get(layout::DELTA_DAYS).as_int() as i32,
        seconds: fields.get(layout::DELTA_SECONDS).as_int() as i32,
        us: fields.get(layout::DELTA_MICROSECONDS).as_int() as i32,
    }
}

/// `check_date_args`.
fn check_date(rt: &mut Rt, year: i32, month: i32, day: i32) -> PyResult<()> {
    if !(MINYEAR..=MAXYEAR).contains(&year) {
        return Err(rt.raise(
            Exc::ValueError,
            format!("year must be in {MINYEAR}..{MAXYEAR}, not {year}"),
        ));
    }
    if !(1..=12).contains(&month) {
        return Err(rt.raise(
            Exc::ValueError,
            format!("month must be in 1..12, not {month}"),
        ));
    }
    let dim = days_in_month(year, month);
    if !(1..=dim).contains(&day) {
        return Err(rt.raise(
            Exc::ValueError,
            format!("day {day} must be in range 1..{dim} for month {month} in year {year}"),
        ));
    }
    Ok(())
}

/// `check_time_args`.
fn check_clock(rt: &mut Rt, clock: Clock) -> PyResult<()> {
    let Clock {
        hour,
        minute,
        second,
        us,
        fold,
    } = clock;
    let message = if !(0..=23).contains(&hour) {
        format!("hour must be in 0..23, not {hour}")
    } else if !(0..=59).contains(&minute) {
        format!("minute must be in 0..59, not {minute}")
    } else if !(0..=59).contains(&second) {
        format!("second must be in 0..59, not {second}")
    } else if !(0..=999_999).contains(&us) {
        format!("microsecond must be in 0..999999, not {us}")
    } else if fold != 0 && fold != 1 {
        format!("fold must be either 0 or 1, not {fold}")
    } else {
        return Ok(());
    };
    Err(rt.raise(Exc::ValueError, message))
}

/// `check_tzinfo_subclass`: `None` or a `tzinfo`.
fn check_tzinfo(rt: &mut Rt, tzinfo: Value) -> PyResult<()> {
    if tzinfo.is_none() || is_a(rt, tzinfo, &TZINFO_TYPE) {
        return Ok(());
    }
    let message = format!(
        "tzinfo argument must be None or of a tzinfo subclass, not type '{}'",
        rt.type_name(tzinfo)
    );
    Err(rt.raise(Exc::TypeError, message))
}

/// A new instance of `class` (a subtype of one of the module's types), fields unbound.
fn allocate(rt: &mut Rt, class: Gc<Type>) -> PyResult<Value> {
    instance::new(rt, class)
}

/// A `date` instance of `class` with unchecked fields (`date_from_pickle`, normalized
/// results).
fn alloc_date(rt: &mut Rt, class: Gc<Type>, year: i32, month: i32, day: i32) -> PyResult<Value> {
    const { assert!(layout::DATE == 0 && layout::DATE_HASH == 1 && layout::DATE_FIELDS == 2) };
    let date = small(layout::pack_date(year, month, day));
    instance::new_with_fields(rt, class, [date, Value::UNBOUND])
}

/// `new_date_ex`: checked fields.
fn new_date(rt: &mut Rt, class: Gc<Type>, year: i32, month: i32, day: i32) -> PyResult<Value> {
    check_date(rt, year, month, day)?;
    alloc_date(rt, class, year, month, day)
}

/// A `datetime` instance of `class` with unchecked fields.
fn alloc_datetime(
    rt: &mut Rt,
    class: Gc<Type>,
    (year, month, day): (i32, i32, i32),
    clock: Clock,
    tzinfo: Value,
) -> PyResult<Value> {
    // (`DATE_HASH` lies between the date and the time.)
    const {
        assert!(
            layout::DATE == 0
                && layout::DATE_HASH == 1
                && layout::DATETIME_TIME == 2
                && layout::DATETIME_TZINFO == 3
                && layout::DATETIME_FIELDS == 4
        );
    };
    let date = small(layout::pack_date(year, month, day));
    instance::new_with_fields(rt, class, [date, Value::UNBOUND, small(clock.pack()), tzinfo])
}

/// `new_datetime_ex2`: checked fields and tzinfo.
fn new_datetime(
    rt: &mut Rt,
    class: Gc<Type>,
    (year, month, day): (i32, i32, i32),
    clock: Clock,
    tzinfo: Value,
) -> PyResult<Value> {
    check_date(rt, year, month, day)?;
    check_clock(rt, clock)?;
    check_tzinfo(rt, tzinfo)?;
    alloc_datetime(rt, class, (year, month, day), clock, tzinfo)
}

/// A `time` instance of `class` with unchecked fields.
fn alloc_time(rt: &mut Rt, class: Gc<Type>, clock: Clock, tzinfo: Value) -> PyResult<Value> {
    const {
        assert!(layout::TIME == 0 && layout::TIME_TZINFO == 1 && layout::TIME_HASH == 2 && layout::TIME_FIELDS == 3);
    };
    instance::new_with_fields(rt, class, [small(clock.pack()), tzinfo, Value::UNBOUND])
}

/// `new_time_ex2`: checked fields and tzinfo.
fn new_time(rt: &mut Rt, class: Gc<Type>, clock: Clock, tzinfo: Value) -> PyResult<Value> {
    check_clock(rt, clock)?;
    check_tzinfo(rt, tzinfo)?;
    alloc_time(rt, class, clock, tzinfo)
}

/// `new_date_subclass_ex`: built directly for `date` and `datetime`, `cls(y, m, d)` for any
/// other class.
fn new_date_subclass(rt: &mut Rt, cls: Value, year: i32, month: i32, day: i32) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(cls);
    if class == Some(registered(rt, &DATE_TYPE)) {
        return new_date(rt, registered(rt, &DATE_TYPE), year, month, day);
    }
    if class == Some(registered(rt, &DATETIME_TYPE)) {
        let datetime = registered(rt, &DATETIME_TYPE);
        return new_datetime(rt, datetime, (year, month, day), Clock::MIDNIGHT, Value::NONE);
    }
    let args = [year, month, day].map(|field| small(i64::from(field)));
    call::call(rt, cls, &args, Value::NONE)
}

/// `call_subclass_fold`: `cls(*args)`, with `fold=1` as a keyword when `fold` is set.
fn call_with_fold(rt: &mut Rt, cls: Value, args: &[Value], fold: i32) -> PyResult<Value> {
    if fold == 0 {
        return call::call(rt, cls, args, Value::NONE);
    }
    let mut all = Vec::with_capacity(args.len() + 1);
    all.extend_from_slice(args);
    all.push(small(i64::from(fold)));
    let name = intern::intern_static(rt, "fold")?;
    let names = tuple::from_slice(rt, &[name])?;
    call::call(rt, cls, &all, names)
}

/// `new_datetime_subclass_fold_ex`.
fn new_datetime_subclass(
    rt: &mut Rt,
    cls: Value,
    date: (i32, i32, i32),
    clock: Clock,
    tzinfo: Value,
) -> PyResult<Value> {
    let datetime = registered(rt, &DATETIME_TYPE);
    if Gc::<Type>::downcast(cls) == Some(datetime) {
        return new_datetime(rt, datetime, date, clock, tzinfo);
    }
    let (year, month, day) = date;
    let args = [
        small(i64::from(year)),
        small(i64::from(month)),
        small(i64::from(day)),
        small(i64::from(clock.hour)),
        small(i64::from(clock.minute)),
        small(i64::from(clock.second)),
        small(i64::from(clock.us)),
        tzinfo,
    ];
    call_with_fold(rt, cls, &args, clock.fold)
}

/// `new_time_subclass_fold_ex`.
fn new_time_subclass(rt: &mut Rt, cls: Value, clock: Clock, tzinfo: Value) -> PyResult<Value> {
    let time = registered(rt, &TIME_TYPE);
    if Gc::<Type>::downcast(cls) == Some(time) {
        return new_time(rt, time, clock, tzinfo);
    }
    let args = [
        small(i64::from(clock.hour)),
        small(i64::from(clock.minute)),
        small(i64::from(clock.second)),
        small(i64::from(clock.us)),
        tzinfo,
    ];
    call_with_fold(rt, cls, &args, clock.fold)
}

/// `new_delta_ex`: `days`, `seconds` and `microseconds` normalized (`normalize_d_s_us`), the
/// day range checked, an instance of `class` (the shared `timedelta(0)` for an exact zero).
fn new_delta_in(
    rt: &mut Rt,
    class: Gc<Type>,
    days: i64,
    seconds: i64,
    microseconds: i64,
) -> PyResult<Value> {
    let seconds = seconds + microseconds.div_euclid(1_000_000);
    let us = microseconds.rem_euclid(1_000_000);
    let days = days + seconds.div_euclid(86_400);
    let seconds = seconds.rem_euclid(86_400);
    if !(-MAX_DELTA_DAYS..=MAX_DELTA_DAYS).contains(&days) {
        let message = match i32::try_from(days) {
            Ok(days) => format!("days={days}; must have magnitude <= {MAX_DELTA_DAYS}"),
            Err(_) => C_INT_OVERFLOW.to_owned(),
        };
        return Err(rt.raise(Exc::OverflowError, message));
    }
    let delta_type = registered(rt, &TIMEDELTA_TYPE);
    if days == 0 && seconds == 0 && us == 0 && class == delta_type {
        let zero = singleton(rt, &ZERO_DELTA);
        if !zero.is_unbound() {
            return Ok(zero);
        }
    }
    const {
        assert!(
            layout::DELTA_DAYS == 0
                && layout::DELTA_SECONDS == 1
                && layout::DELTA_MICROSECONDS == 2
                && layout::DELTA_HASH == 3
                && layout::DELTA_FIELDS == 4
        );
    };
    instance::new_with_fields(rt, class, [small(days), small(seconds), small(us), Value::UNBOUND])
}

/// `new_delta(d, s, us, 1)`: an exact `timedelta`.
fn new_delta(rt: &mut Rt, days: i64, seconds: i64, microseconds: i64) -> PyResult<Value> {
    let class = registered(rt, &TIMEDELTA_TYPE);
    new_delta_in(rt, class, days, seconds, microseconds)
}

/// `microseconds_to_delta_ex` for a count that fits `i128`.
fn delta_from_us(rt: &mut Rt, class: Gc<Type>, us: i128) -> PyResult<Value> {
    let seconds = us.div_euclid(1_000_000);
    let us = us.rem_euclid(1_000_000) as i64;
    let days = seconds.div_euclid(86_400);
    let seconds = seconds.rem_euclid(86_400) as i64;
    let Ok(days) = i32::try_from(days) else {
        return Err(rt.raise(Exc::OverflowError, C_INT_OVERFLOW));
    };
    new_delta_in(rt, class, i64::from(days), seconds, us)
}

/// `microseconds_to_delta` of the result of an arithmetic protocol call: an exact `timedelta`.
fn delta_from_us_value(rt: &mut Rt, us: Value) -> PyResult<Value> {
    let class = registered(rt, &TIMEDELTA_TYPE);
    delta_from_us_value_in(rt, class, us)
}

/// `microseconds_to_delta_ex(us, class)` for any `us` (an int subclass, or whatever an
/// overridden operator returned): exact ints that fit `i128` divide natively; anything else
/// goes through `divmod()` and C `int` conversions as CPython's does, with its errors.
fn delta_from_us_value_in(rt: &mut Rt, class: Gc<Type>, us: Value) -> PyResult<Value> {
    if us.is_int_or_bool() {
        return delta_from_us(rt, class, i128::from(us.as_int()));
    }
    if let Some(small) = int::exact_small(us) {
        return delta_from_us(rt, class, small);
    }
    let (seconds, us) = checked_divmod(rt, us, 1_000_000)?;
    let us = clinic::c_int(rt, us, 0)?;
    if !(0..1_000_000).contains(&us) {
        return Err(rt.raise(Exc::TypeError, "divmod() returned a value out of range"));
    }
    let (days, seconds) = checked_divmod(rt, seconds, 86_400)?;
    let seconds = clinic::c_int(rt, seconds, 0)?;
    if !(0..86_400).contains(&seconds) {
        return Err(rt.raise(Exc::TypeError, "divmod() returned a value out of range"));
    }
    let days = clinic::c_int(rt, days, 0)?;
    new_delta_in(rt, class, i64::from(days), i64::from(seconds), i64::from(us))
}

/// `checked_divmod(a, b)`: `divmod(a, b)`, which must return a 2-tuple.
fn checked_divmod(rt: &mut Rt, a: Value, b: i64) -> PyResult<(Value, Value)> {
    let b = int::from_i64(rt, b)?;
    let result = number::binary_op(rt, BinOp::DivMod, a, b)?;
    let Some(pair) = Gc::<tuple::Tuple>::downcast(result) else {
        let message = format!("divmod() returned non-tuple (type {})", rt.type_name(result));
        return Err(rt.raise(Exc::TypeError, message));
    };
    if tuple::len(pair) != 2 {
        let message = format!("divmod() returned a tuple of size {}", tuple::len(pair));
        return Err(rt.raise(Exc::TypeError, message));
    }
    Ok((tuple::item(pair, 0), tuple::item(pair, 1)))
}

/// `normalize_y_m_d` for a month in `1..=12`: `None` when the result leaves years 1..=9999.
fn normalize_date(year: i64, month: i64, day: i64) -> Option<(i32, i32, i32)> {
    let (mut year, mut month, mut day) = (year, month, day);
    let dim = i64::from(days_in_month(year as i32, month as i32));
    if day < 1 || day > dim {
        if day == 0 {
            month -= 1;
            if month > 0 {
                day = i64::from(days_in_month(year as i32, month as i32));
            } else {
                year -= 1;
                month = 12;
                day = 31;
            }
        } else if day == dim + 1 {
            month += 1;
            day = 1;
            if month > 12 {
                month = 1;
                year += 1;
            }
        } else {
            let ordinal = i64::from(ymd_to_ord(year as i32, month as i32, 1)) + day - 1;
            if !(1..=MAX_ORDINAL).contains(&ordinal) {
                return None;
            }
            return Some(ord_to_ymd(ordinal as i32));
        }
    }
    (i64::from(MINYEAR)..=i64::from(MAXYEAR))
        .contains(&year)
        .then_some((year as i32, month as i32, day as i32))
}

/// `normalize_datetime`: the date and time `days`, `seconds` and `microseconds` after the
/// given ones (each may be negative); `None` outside years 1..=9999.
fn shift(
    date: (i32, i32, i32),
    clock: Clock,
    days: i64,
    seconds: i64,
    microseconds: i64,
) -> Option<((i32, i32, i32), Clock)> {
    let us = i64::from(clock.us) + microseconds;
    let second = i64::from(clock.second) + seconds + us.div_euclid(1_000_000);
    let minute = i64::from(clock.minute) + second.div_euclid(60);
    let hour = i64::from(clock.hour) + minute.div_euclid(60);
    let day = i64::from(date.2) + days + hour.div_euclid(24);
    let date = normalize_date(i64::from(date.0), i64::from(date.1), day)?;
    Some((
        date,
        Clock {
            hour: hour.rem_euclid(24) as i32,
            minute: minute.rem_euclid(60) as i32,
            second: second.rem_euclid(60) as i32,
            us: us.rem_euclid(1_000_000) as i32,
            fold: 0,
        },
    ))
}

/// `diff_to_bool`: the rich comparison `op` of an ordering.
fn compare_result(order: core::cmp::Ordering, op: RichOp) -> Value {
    use core::cmp::Ordering::{Equal, Greater, Less};
    Value::from_bool(match op {
        RichOp::Lt => order == Less,
        RichOp::Le => order != Greater,
        RichOp::Eq => order == Equal,
        RichOp::Ne => order != Equal,
        RichOp::Gt => order == Greater,
        RichOp::Ge => order != Less,
    })
}

/// A Python `int` (or `bool`, or a subclass): `PyLong_Check`.
fn is_int(value: Value) -> bool {
    value.is_int_or_bool() || int::python_object(value).is_some()
}

/// The `float` (or subclass) payload: `PyFloat_Check`.
fn float_value(rt: &Rt, value: Value) -> Option<f64> {
    objects::float::value(rt, value)
}

/// `PyArg` `i`: an `int` through `__index__`, with the C range messages.
fn arg_int(rt: &mut Rt, value: Value) -> PyResult<i32> {
    clinic::required_c_int(rt, value)
}

/// The parameters of a `PyArg_ParseTupleAndKeywords` format: its parameter names, how many
/// are required, how many may be passed by position (the rest follow `$`), whether keywords
/// are accepted, and the function name its messages show (`None`: "function").
struct Params<const N: usize> {
    name: Option<&'static str>,
    names: [&'static str; N],
    required: usize,
    positional: usize,
    keywords: bool,
}

impl<const N: usize> Params<N> {
    /// "name()" or "function".
    fn callee(&self) -> String {
        self.name
            .map_or_else(|| "function".to_owned(), |name| format!("{name}()"))
    }
}

/// `vgetargskeywords`: binds `args` (positional values then keyword values) and `kwnames` to
/// `params`, absent parameters `Value::MISSING`, with CPython's messages.
fn parse<const N: usize>(
    rt: &mut Rt,
    params: &Params<N>,
    args: &[Value],
    kwnames: Value,
) -> PyResult<[Value; N]> {
    let names = Gc::<tuple::Tuple>::downcast(kwnames);
    let keywords = names.map_or(0, tuple::len);
    let positional = args.len() - keywords;
    let plural = |count: usize| if count == 1 { "" } else { "s" };
    if keywords > 0 && !params.keywords {
        let name = params.name.unwrap_or("function");
        return Err(rt.raise(
            Exc::TypeError,
            format!("{name}() takes no keyword arguments"),
        ));
    }
    if args.len() > N {
        // Clinic's keyword parser (`_PyArg_UnpackKeywords`) always says "at most"; the
        // positional-only check (`_PyArg_CheckPositional`) says "exactly" for a fixed count.
        let quantity = if params.keywords || params.required < N {
            "at most"
        } else {
            "exactly"
        };
        let message = format!(
            "{} takes {quantity} {N} argument{} ({} given)",
            params.callee(),
            plural(N),
            args.len()
        );
        return Err(rt.raise(Exc::TypeError, message));
    }
    if positional > params.positional {
        let quantity = if params.required < params.positional {
            "at most"
        } else {
            "exactly"
        };
        let message = format!(
            "{} takes {quantity} {} positional argument{} ({positional} given)",
            params.callee(),
            params.positional,
            plural(params.positional)
        );
        return Err(rt.raise(Exc::TypeError, message));
    }
    let keyword_at = |name: &str| {
        names.and_then(|names| {
            (0..keywords).find(|&index| crate::module::name_is(tuple::item(names, index), name))
        })
    };
    let mut values = Value::padded::<N>(&args[..positional]);
    for (index, &name) in params.names.iter().enumerate() {
        let keyword = keyword_at(name);
        if index < positional {
            if keyword.is_some() {
                let message = format!(
                    "argument for {} given by name ('{name}') and position ({})",
                    params.callee(),
                    index + 1
                );
                return Err(rt.raise(Exc::TypeError, message));
            }
        } else if let Some(keyword) = keyword {
            values[index] = args[positional + keyword];
        } else if index < params.required {
            let message = format!(
                "{} missing required argument '{name}' (pos {})",
                params.callee(),
                index + 1
            );
            return Err(rt.raise(Exc::TypeError, message));
        }
    }
    if let Some(names) = names {
        for index in 0..keywords {
            let keyword = tuple::item(names, index);
            if params
                .names
                .iter()
                .any(|&name| crate::module::name_is(keyword, name))
            {
                continue;
            }
            let keyword = Gc::<string::Str>::downcast(keyword)
                .map_or_else(String::new, |text| text.to_string());
            let hint = vm::call::suggestion(&keyword, &params.names[..])
                .map_or_else(String::new, |close| format!(". Did you mean '{close}'?"));
            let callee = params
                .name
                .map_or_else(|| "this function".to_owned(), |name| format!("{name}()"));
            let message = format!("{callee} got an unexpected keyword argument '{keyword}'{hint}");
            return Err(rt.raise(Exc::TypeError, message));
        }
    }
    Ok(values)
}

/// `PyArg` `U`: a `str` argument, or clinic's `_PyArg_BadArgument` message.
fn str_arg(rt: &mut Rt, function: &str, position: usize, value: Value) -> PyResult<Value> {
    if Gc::<string::Str>::downcast(value).is_some() {
        return Ok(value);
    }
    let message = format!(
        "{function}() argument {position} must be str, not {}",
        clinic::argument_type(rt, value)
    );
    Err(rt.raise(Exc::TypeError, message))
}

/// `obj.name(*args)`.
fn call_method(rt: &mut Rt, object: Value, name: &'static str, args: &[Value]) -> PyResult<Value> {
    let key = intern::intern_static(rt, name)?;
    let method = objects::attribute::getattr(rt, object, key)?;
    call::call(rt, method, args, Value::NONE)
}

/// `module.name` of an imported module (`PyImport_ImportModuleAttrString`).
fn module_attr(rt: &mut Rt, module: &'static str, name: &'static str) -> PyResult<Value> {
    let module = rt.import_module(module)?;
    let key = intern::intern_static(rt, name)?;
    objects::attribute::getattr(rt, module, key)
}

/// `_PyLong_DivmodNear`: `a / b` rounded half to even, for Python ints (subclasses by their
/// value: `int`'s own arithmetic, not their operators).
fn divide_nearest(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    if !is_int(a) || !is_int(b) {
        return Err(rt.raise(Exc::TypeError, "non-integer arguments in division"));
    }
    if let (Some(x), Some(y)) = (int::small(a), int::small(b))
        && y != 0
        && let Some(quotient) = divide_nearest_i128(x, y)
    {
        return int::from_i128(rt, quotient);
    }
    let (a, b) = (int::to_exact(rt, a)?, int::to_exact(rt, b)?);
    let pair = number::binary_op(rt, BinOp::DivMod, a, b)?;
    let pair = Gc::<tuple::Tuple>::downcast(pair).expect("int divmod gives a pair");
    let (quotient, remainder) = (tuple::item(pair, 0), tuple::item(pair, 1));
    let twice = number::binary_op(rt, BinOp::Add, remainder, remainder)?;
    let beyond = if int::is_negative(b) {
        RichOp::Lt
    } else {
        RichOp::Gt
    };
    let greater = compare::compare_bool(rt, twice, b, beyond)?;
    let half = compare::eq(rt, twice, b)?;
    let odd = {
        let bit = number::binary_op(rt, BinOp::And, quotient, small(1))?;
        number::truthy(rt, bit)?
    };
    if greater || (half && odd) {
        number::binary_op(rt, BinOp::Add, quotient, small(1))
    } else {
        Ok(quotient)
    }
}

/// [`divide_nearest`] in `i128`; `None` on overflow.
fn divide_nearest_i128(a: i128, b: i128) -> Option<i128> {
    let mut quotient = a.checked_div(b)?;
    let mut remainder = a % b;
    if remainder != 0 && ((remainder < 0) != (b < 0)) {
        quotient -= 1;
        remainder += b;
    }
    let twice = remainder.checked_mul(2)?;
    let greater = if b < 0 { twice < b } else { twice > b };
    if greater || (twice == b && quotient & 1 == 1) {
        quotient += 1;
    }
    Some(quotient)
}

/// A static type of the module: registry key, name, instance fields, flags, namespace, doc.
struct TypeDef {
    key: &'static TypeKey,
    name: &'static str,
    fields: u16,
    flags: TypeFlags,
    methods: &'static [MethodDef],
    doc: &'static str,
}

/// Builds the static type `def` over `bases` and registers it.
fn install_type(vm: &mut VmThread, def: &TypeDef, bases: &[Gc<Type>]) -> PyResult<Gc<Type>> {
    let class = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: def.name,
            module: "datetime",
            doc: Some(def.doc),
            layout: instance::layout(def.fields),
            flags: def.flags,
            methods: def.methods,
        },
        bases,
    )?;
    vm.register_type(def.key, class);
    Ok(class)
}

/// Sets the class attribute `name` of a static type (`min`, `max`, `resolution`, `utc`).
fn class_constant(rt: &mut Rt, class: Gc<Type>, name: &'static str, value: Value) -> PyResult<()> {
    let key = intern::intern_static(rt, name)?;
    let namespace = Gc::<dict::Dict>::exact(class.dict.get()).expect("type namespace");
    dict::setitem(rt, namespace, key, value)?;
    objects::slots::type_modified(rt, class, objects::slots::Change::Attribute)
}

/// Builds the types and their constants once per interpreter: a re-import
/// (`del sys.modules['_datetime']`) finds the registered types (ADR 0115).
fn install_types(vm: &mut VmThread) -> PyResult<()> {
    if vm.registered_type(&DATE_TYPE).is_some() {
        return Ok(());
    }
    let base = TypeFlags::BASE_TYPE;
    let delta = install_type(
        vm,
        &TypeDef {
            key: &TIMEDELTA_TYPE,
            name: "timedelta",
            fields: layout::DELTA_FIELDS,
            flags: base,
            methods: delta::METHODS,
            doc: delta::DOC,
        },
        &[],
    )?;
    let date = install_type(
        vm,
        &TypeDef {
            key: &DATE_TYPE,
            name: "date",
            fields: layout::DATE_FIELDS,
            flags: base,
            methods: date::METHODS,
            doc: date::DOC,
        },
        &[],
    )?;
    let tzinfo = install_type(
        vm,
        &TypeDef {
            key: &TZINFO_TYPE,
            name: "tzinfo",
            fields: 0,
            flags: base,
            methods: zone::TZINFO_METHODS,
            doc: zone::TZINFO_DOC,
        },
        &[],
    )?;
    let time = install_type(
        vm,
        &TypeDef {
            key: &TIME_TYPE,
            name: "time",
            fields: layout::TIME_FIELDS,
            flags: base,
            methods: timeofday::METHODS,
            doc: timeofday::DOC,
        },
        &[],
    )?;
    let datetime = install_type(
        vm,
        &TypeDef {
            key: &DATETIME_TYPE,
            name: "datetime",
            fields: layout::DATETIME_FIELDS,
            flags: base,
            methods: moment::METHODS,
            doc: moment::DOC,
        },
        &[date],
    )?;
    let timezone = install_type(
        vm,
        &TypeDef {
            key: &TIMEZONE_TYPE,
            name: "timezone",
            fields: layout::ZONE_FIELDS,
            flags: TypeFlags::NONE,
            methods: zone::TIMEZONE_METHODS,
            doc: zone::TIMEZONE_DOC,
        },
        &[tzinfo],
    )?;
    let tuple_type = vm.rt.ty(BuiltinType::Tuple);
    let isocalendar = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "IsoCalendarDate",
            module: "datetime",
            doc: Some(date::ISOCALENDAR_DOC),
            layout: InstanceLayout {
                fields: 0,
                ..InstanceLayout::family(ObjKind::Tuple)
            },
            flags: TypeFlags::SEQUENCE,
            methods: date::ISOCALENDAR_METHODS,
        },
        &[tuple_type],
    )?;
    vm.register_type(&ISOCALENDAR_TYPE, isocalendar);

    let rt = &mut vm.rt;
    // `timedelta(0)` first: every other constant may be zero.
    let zero = allocate(rt, delta)?;
    for index in [
        layout::DELTA_DAYS,
        layout::DELTA_SECONDS,
        layout::DELTA_MICROSECONDS,
    ] {
        set_field(rt, zero, index, small(0));
    }
    vm.set_state(&ZERO_DELTA, zero);
    let rt = &mut vm.rt;
    let utc = allocate(rt, timezone)?;
    set_field(rt, utc, layout::ZONE_OFFSET, zero);
    set_field(rt, utc, layout::ZONE_NAME, Value::NONE);
    vm.set_state(&UTC, utc);
    let rt = &mut vm.rt;
    let epoch = alloc_datetime(rt, datetime, (1970, 1, 1), Clock::MIDNIGHT, utc)?;
    vm.set_state(&EPOCH, epoch);

    let rt = &mut vm.rt;
    let constants = [
        (delta, "resolution", new_delta_in(rt, delta, 0, 0, 1)?),
        (delta, "min", new_delta_in(rt, delta, -MAX_DELTA_DAYS, 0, 0)?),
        (
            delta,
            "max",
            new_delta_in(rt, delta, MAX_DELTA_DAYS, 86_399, 999_999)?,
        ),
        (date, "min", alloc_date(rt, date, 1, 1, 1)?),
        (date, "max", alloc_date(rt, date, MAXYEAR, 12, 31)?),
        (date, "resolution", new_delta_in(rt, delta, 1, 0, 0)?),
        (time, "min", alloc_time(rt, time, Clock::MIDNIGHT, Value::NONE)?),
        (
            time,
            "max",
            alloc_time(
                rt,
                time,
                Clock {
                    hour: 23,
                    minute: 59,
                    second: 59,
                    us: 999_999,
                    fold: 0,
                },
                Value::NONE,
            )?,
        ),
        (time, "resolution", new_delta_in(rt, delta, 0, 0, 1)?),
        (
            datetime,
            "min",
            alloc_datetime(rt, datetime, (1, 1, 1), Clock::MIDNIGHT, Value::NONE)?,
        ),
        (
            datetime,
            "max",
            alloc_datetime(
                rt,
                datetime,
                (MAXYEAR, 12, 31),
                Clock {
                    hour: 23,
                    minute: 59,
                    second: 59,
                    us: 999_999,
                    fold: 0,
                },
                Value::NONE,
            )?,
        ),
        (datetime, "resolution", new_delta_in(rt, delta, 0, 0, 1)?),
        (timezone, "utc", utc),
        (timezone, "min", zone::fixed(rt, -1, 60)?),
        (timezone, "max", zone::fixed(rt, 0, (23 * 60 + 59) * 60)?),
    ];
    for (class, name, value) in constants {
        class_constant(rt, class, name, value)?;
    }
    Ok(())
}

/// Creates `_datetime`: the types (once per interpreter) and the module constants.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    install_types(vm)?;
    let module = crate::module::new(vm, "_datetime")?;
    let doc = string::from_str(&mut vm.rt, "Fast implementation of the datetime module.")?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for (name, key) in [
        ("date", &DATE_TYPE),
        ("datetime", &DATETIME_TYPE),
        ("time", &TIME_TYPE),
        ("timedelta", &TIMEDELTA_TYPE),
        ("timezone", &TIMEZONE_TYPE),
        ("tzinfo", &TZINFO_TYPE),
    ] {
        let class = registered(&vm.rt, key).value(&vm.rt);
        crate::module::add(vm, module, name, class)?;
    }
    crate::module::add(vm, module, "MINYEAR", small(i64::from(MINYEAR)))?;
    crate::module::add(vm, module, "MAXYEAR", small(i64::from(MAXYEAR)))?;
    let utc = utc(&vm.rt);
    crate::module::add(vm, module, "UTC", utc)?;
    Ok(module)
}

#[cfg(test)]
mod tests {
    use super::{Clock, divide_nearest_i128, layout, normalize_date, ord_to_ymd, ymd_to_ord};

    /// Packed times keep every field CPython's pickles can carry, and order like `memcmp`.
    #[test]
    fn packed_fields_round_trip_and_order() {
        let clock = Clock {
            hour: 23,
            minute: 255,
            second: 255,
            us: 0xff_ffff,
            fold: 1,
        };
        assert_eq!(Clock::unpack(clock.pack()), clock);
        assert!(clock.pack() < 1 << 46);
        assert_eq!(layout::unpack_date(layout::pack_date(65535, 12, 255)), (65535, 12, 255));
        let early = Clock { us: 999_999, fold: 1, ..Clock::MIDNIGHT };
        let late = Clock { second: 1, ..Clock::MIDNIGHT };
        assert!(layout::time_order(early.pack()) < layout::time_order(late.pack()));
    }

    /// Ordinals round-trip over the whole range, and day overflow carries as C's
    /// `normalize_y_m_d` does.
    #[test]
    fn calendar_arithmetic() {
        for ordinal in (1..=3_652_059).step_by(97) {
            let (year, month, day) = ord_to_ymd(ordinal);
            assert_eq!(ymd_to_ord(year, month, day), ordinal);
        }
        assert_eq!(normalize_date(2000, 1, 0), Some((1999, 12, 31)));
        assert_eq!(normalize_date(2000, 2, 30), Some((2000, 3, 1)));
        assert_eq!(normalize_date(9999, 12, 32), None);
        assert_eq!(normalize_date(1, 1, 0), None);
    }

    /// Round half to even, toward the floor's sign rules (`_PyLong_DivmodNear`).
    #[test]
    fn nearest_division() {
        assert_eq!(divide_nearest_i128(5, 2), Some(2));
        assert_eq!(divide_nearest_i128(7, 2), Some(4));
        assert_eq!(divide_nearest_i128(-5, 2), Some(-2));
        assert_eq!(divide_nearest_i128(5, -2), Some(-2));
        assert_eq!(divide_nearest_i128(-7, -2), Some(4));
        assert_eq!(divide_nearest_i128(1, 3), Some(0));
        assert_eq!(divide_nearest_i128(2, 3), Some(1));
    }
}
