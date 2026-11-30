//! POSIX clocks and calendar time, backed by the host's libc.

use std::ffi::{CStr, CString, c_char, c_int, c_long};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use abi::Value;
use objects::structseq::StructSeqField;
use objects::tuple::Tuple;
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Rt, attribute, call, dict, instance, int, intern,
    number, string, structseq, tuple,
};
use vm::{TypeKey, VmThread};

/// Registry identity of the nine-element time record with two non-sequence fields.
pub static STRUCT_TIME: TypeKey = TypeKey::new("time.struct_time");

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Timespec {
    sec: libc::time_t,
    nsec: c_long,
}

// Darwin and the supported Unix hosts use the BSD extended struct tm layout.
#[repr(C)]
#[derive(Clone, Copy)]
struct Tm {
    sec: c_int,
    min: c_int,
    hour: c_int,
    mday: c_int,
    mon: c_int,
    year: c_int,
    wday: c_int,
    yday: c_int,
    isdst: c_int,
    gmtoff: c_long,
    zone: *const c_char,
}

unsafe extern "C" {
    #[link_name = "clock_gettime"]
    fn c_clock_gettime(clock: c_int, result: *mut Timespec) -> c_int;
    #[link_name = "clock_getres"]
    fn c_clock_getres(clock: c_int, result: *mut Timespec) -> c_int;
    #[cfg(not(target_os = "emscripten"))]
    #[link_name = "clock_settime"]
    fn c_clock_settime(clock: c_int, result: *const Timespec) -> c_int;
    #[link_name = "gmtime_r"]
    fn c_gmtime(seconds: *const libc::time_t, result: *mut Tm) -> *mut Tm;
    #[link_name = "localtime_r"]
    fn c_localtime(seconds: *const libc::time_t, result: *mut Tm) -> *mut Tm;
    #[link_name = "mktime"]
    fn c_mktime(value: *mut Tm) -> libc::time_t;
    #[link_name = "strftime"]
    fn c_strftime(buffer: *mut c_char, size: usize, format: *const c_char, tm: *const Tm) -> usize;
    #[link_name = "tzset"]
    fn c_tzset();
    static mut tzname: [*const c_char; 2];
    #[cfg(target_os = "emscripten")]
    fn emscripten_sleep(milliseconds: u32);
    #[cfg(target_os = "macos")]
    fn mach_absolute_time() -> u64;
    #[cfg(target_os = "macos")]
    fn mach_timebase_info(info: *mut Timebase) -> c_int;
}

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Default)]
struct Timebase {
    numer: u32,
    denom: u32,
}

#[cfg(target_os = "macos")]
const CLOCKS: &[(&str, i64)] = &[
    ("CLOCK_REALTIME", 0),
    ("CLOCK_MONOTONIC", 6),
    ("CLOCK_MONOTONIC_RAW", 4),
    ("CLOCK_MONOTONIC_RAW_APPROX", 5),
    ("CLOCK_UPTIME_RAW", 8),
    ("CLOCK_UPTIME_RAW_APPROX", 9),
    ("CLOCK_PROCESS_CPUTIME_ID", 12),
    ("CLOCK_THREAD_CPUTIME_ID", 16),
];
#[cfg(not(target_os = "macos"))]
const CLOCKS: &[(&str, i64)] = &[
    ("CLOCK_REALTIME", 0),
    ("CLOCK_MONOTONIC", 1),
    ("CLOCK_MONOTONIC_RAW", 4),
    ("CLOCK_PROCESS_CPUTIME_ID", 2),
    ("CLOCK_THREAD_CPUTIME_ID", 3),
    ("CLOCK_BOOTTIME", 7),
];

fn clock_id(name: &str) -> c_int {
    CLOCKS
        .iter()
        .find(|(n, _)| *n == name)
        .expect("supported clock")
        .1 as c_int
}

fn os_error(rt: &mut Rt) -> objects::Raised {
    os_error_from(rt, &std::io::Error::last_os_error())
}

/// `OSError(errno, strerror)` for `error`.
fn os_error_from(rt: &mut Rt, error: &std::io::Error) -> objects::Raised {
    let errno = error.raw_os_error().unwrap_or(22);
    let message = error.to_string();
    // std's Display appends " (os error N)"; OSError formats that itself.
    let message = message.split(" (os error ").next().unwrap_or(&message);
    let text = match string::from_str(rt, message) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let args = match tuple::from_slice(rt, &[Value::int(i64::from(errno)).expect("errno"), text]) {
        Ok(value) => value,
        Err(error) => return error,
    };
    rt.raise(Exc::OSError, objects::ErrArg::Args(args))
}

fn read_clock(rt: &mut Rt, clock: c_int) -> PyResult<Timespec> {
    let mut result = Timespec::default();
    // SAFETY: result points to a writable timespec with the host ABI layout.
    if unsafe { c_clock_gettime(clock, &raw mut result) } != 0 {
        return Err(os_error(rt));
    }
    Ok(result)
}

fn clock_value(rt: &mut Rt, clock: c_int) -> PyResult<Value> {
    let ts = read_clock(rt, clock)?;
    Ok(Value::from_f64(ts.sec as f64 + ts.nsec as f64 * 1e-9))
}

fn clock_ns(rt: &mut Rt, clock: c_int) -> PyResult<Value> {
    let ts = read_clock(rt, clock)?;
    int::from_i128(rt, i128::from(ts.sec) * 1_000_000_000 + i128::from(ts.nsec))
}

fn time(rt: &mut Rt, _: Value) -> PyResult<Value> {
    clock_value(rt, clock_id("CLOCK_REALTIME"))
}

fn time_ns(rt: &mut Rt, _: Value) -> PyResult<Value> {
    clock_ns(rt, clock_id("CLOCK_REALTIME"))
}

#[cfg_attr(
    target_os = "macos",
    expect(
        unused_variables,
        clippy::needless_pass_by_ref_mut,
        reason = "the Mach clock needs no interpreter"
    )
)]
fn monotonic_ticks(rt: &mut Rt) -> PyResult<(u64, u32, u32)> {
    #[cfg(target_os = "macos")]
    {
        let mut base = Timebase::default();
        // SAFETY: the kernel writes one initialized timebase record, and the clock
        // primitive has no arguments or memory effects visible to Rust.
        unsafe {
            mach_timebase_info(&raw mut base);
            Ok((mach_absolute_time(), base.numer, base.denom))
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let value = read_clock(rt, clock_id("CLOCK_MONOTONIC"))?;
        Ok(((value.sec as u64) * 1_000_000_000 + value.nsec as u64, 1, 1))
    }
}

fn monotonic(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let (ticks, numer, denom) = monotonic_ticks(rt)?;
    Ok(Value::from_f64(
        ticks as f64 * f64::from(numer) / f64::from(denom) * 1e-9,
    ))
}

fn monotonic_ns(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let (ticks, numer, denom) = monotonic_ticks(rt)?;
    let nanos = u128::from(ticks) * u128::from(numer) / u128::from(denom);
    int::from_i128(rt, nanos as i128)
}

fn process_time(rt: &mut Rt, _: Value) -> PyResult<Value> {
    clock_value(rt, clock_id("CLOCK_PROCESS_CPUTIME_ID"))
}

fn process_time_ns(rt: &mut Rt, _: Value) -> PyResult<Value> {
    clock_ns(rt, clock_id("CLOCK_PROCESS_CPUTIME_ID"))
}

fn thread_time(rt: &mut Rt, _: Value) -> PyResult<Value> {
    clock_value(rt, clock_id("CLOCK_THREAD_CPUTIME_ID"))
}

fn thread_time_ns(rt: &mut Rt, _: Value) -> PyResult<Value> {
    clock_ns(rt, clock_id("CLOCK_THREAD_CPUTIME_ID"))
}

/// How a float time is rounded to a whole number of units (CPython's `_PyTime_round_t`).
#[derive(Clone, Copy)]
pub(crate) enum Round {
    /// Toward minus infinity.
    Floor,
    /// Toward plus infinity.
    Ceiling,
    /// Away from zero (`_PyTime_ROUND_TIMEOUT`).
    Timeout,
    /// To nearest, ties to even (`_PyTime_ROUND_HALF_EVEN`).
    HalfEven,
}

impl Round {
    fn apply(self, value: f64) -> f64 {
        match self {
            Self::Floor => value.floor(),
            Self::Ceiling => value.ceil(),
            Self::Timeout if value >= 0.0 => value.ceil(),
            Self::Timeout => value.floor(),
            Self::HalfEven => value.round_ties_even(),
        }
    }
}

/// True for the values CPython converts as integers (`PyIndex_Check`).
fn has_index(rt: &Rt, value: Value) -> bool {
    value.is_int_or_bool()
        || value.is_bigint()
        || rt.type_of(value).slot(objects::Slot::Index).is_some()
}

fn nan_error(rt: &mut Rt) -> objects::Raised {
    rt.raise(Exc::ValueError, "Invalid value NaN (not a number)")
}

fn time_t_overflow(rt: &mut Rt) -> objects::Raised {
    rt.raise(
        Exc::OverflowError,
        "timestamp out of range for platform time_t",
    )
}

fn pytime_overflow(rt: &mut Rt) -> objects::Raised {
    rt.raise(Exc::OverflowError, "timestamp out of range for C PyTime_t")
}

/// CPython's `pytime_from_object`: a duration of `unit_ns`-nanosecond units as whole
/// nanoseconds. `__index__` values are exact; anything else goes through `float()`
/// conversion (`must be real number, not T`) and is rounded by `round`.
pub(crate) fn object_to_ns(rt: &mut Rt, value: Value, unit_ns: i64, round: Round) -> PyResult<i64> {
    if has_index(rt, value) {
        let units = number::index(rt, value)?;
        return int::to_i64(units)
            .and_then(|units| units.checked_mul(unit_ns))
            .ok_or_else(|| pytime_overflow(rt));
    }
    let amount = number::as_f64(rt, value)?;
    if amount.is_nan() {
        return Err(nan_error(rt));
    }
    let scaled = round.apply(amount * unit_ns as f64);
    if !(-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&scaled) {
        return Err(pytime_overflow(rt));
    }
    Ok(scaled as i64)
}

/// CPython's `_PyTime_ObjectToTime_t`: whole seconds of a timestamp.
pub(crate) fn object_to_time_t(rt: &mut Rt, value: Value, round: Round) -> PyResult<i64> {
    if has_index(rt, value) {
        let seconds = number::index(rt, value)?;
        return int::to_i64(seconds).ok_or_else(|| time_t_overflow(rt));
    }
    let amount = number::as_f64(rt, value)?;
    if amount.is_nan() {
        return Err(nan_error(rt));
    }
    let whole = round.apply(amount).trunc();
    if !(-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&whole) {
        return Err(time_t_overflow(rt));
    }
    Ok(whole as i64)
}

/// CPython's `pytime_object_to_denominator`: whole seconds and the rounded fraction in
/// units of `1 / denominator` seconds, the fraction always in `0..denominator`.
pub(crate) fn object_to_fraction(
    rt: &mut Rt,
    value: Value,
    denominator: i64,
    round: Round,
) -> PyResult<(i64, i64)> {
    if has_index(rt, value) {
        let seconds = number::index(rt, value)?;
        let seconds = int::to_i64(seconds).ok_or_else(|| time_t_overflow(rt))?;
        return Ok((seconds, 0));
    }
    let amount = number::as_f64(rt, value)?;
    if amount.is_nan() {
        return Err(nan_error(rt));
    }
    let scale = denominator as f64;
    let mut whole = amount.trunc();
    let mut fraction = round.apply((amount - whole) * scale);
    if fraction >= scale {
        fraction -= scale;
        whole += 1.0;
    } else if fraction < 0.0 {
        fraction += scale;
        whole -= 1.0;
    }
    if !(-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&whole) {
        return Err(time_t_overflow(rt));
    }
    Ok((whole as i64, fraction as i64))
}

/// Sleeps with the GIL released (other threads run meanwhile); on the main thread a signal
/// ends the wait early, its Python handler runs and, unless it raised, the sleep continues to
/// the deadline (PEP 475).
pub(crate) fn sleep_seconds(rt: &mut Rt, seconds: f64) -> PyResult<()> {
    if seconds < 0.0 {
        return Err(rt.raise(Exc::ValueError, "sleep length must be non-negative"));
    }
    if !seconds.is_finite() || seconds > 9_223_372_036.854_775 {
        return Err(rt.raise(
            Exc::OverflowError,
            "timestamp out of range for platform time_t",
        ));
    }
    let deadline = Instant::now()
        .checked_add(Duration::from_secs_f64(seconds))
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "timestamp out of range for platform time_t",
            )
        })?;
    // SAFETY: native functions run only in a VmThread, whose Rt is its first field.
    let vm = unsafe { VmThread::from_rt(rt) };
    loop {
        vm.service_poll()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            if seconds == 0.0 {
                #[cfg(not(target_os = "emscripten"))]
                vm.allow_threads(std::thread::yield_now);
                #[cfg(target_os = "emscripten")]
                browser_sleep(0);
            }
            return Ok(());
        }
        #[cfg(not(target_os = "emscripten"))]
        vm.park(None, Some(deadline));
        #[cfg(target_os = "emscripten")]
        {
            // JS timers accept at most a signed 32-bit millisecond delay.
            let millis = remaining.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128);
            browser_sleep(millis as u32);
        }
    }
}

#[cfg(target_os = "emscripten")]
fn browser_sleep(milliseconds: u32) {
    // SAFETY: the browser uses Asyncify, and its host serializes calls into the VM.
    unsafe { emscripten_sleep(milliseconds) };
}

fn sleep(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let nanoseconds = object_to_ns(rt, value, 1_000_000_000, Round::Timeout)?;
    sleep_seconds(rt, nanoseconds as f64 / 1e9)?;
    Ok(Value::NONE)
}

const fn blank_tm() -> Tm {
    // SAFETY: the C tm record has only integers and a nullable raw pointer.
    unsafe { std::mem::zeroed() }
}

// Serialize x2's libc timezone calls and every read of tzname. Copy any
// libc-owned local timezone name before releasing this process-wide lock.
static TIMEZONE_LOCK: Mutex<()> = Mutex::new(());

fn lock_timezone() -> MutexGuard<'static, ()> {
    TIMEZONE_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

fn timezone_name(index: usize, _lock: &MutexGuard<'static, ()>) -> CString {
    // SAFETY: the lock excludes x2's timezone updates. Each slot is either
    // NULL or points to a NUL-terminated libc-owned name valid under the lock.
    unsafe {
        let name = tzname[index];
        if name.is_null() {
            CString::default()
        } else {
            CStr::from_ptr(name).to_owned()
        }
    }
}

fn calendar(rt: &mut Rt, timestamp: libc::time_t, local: Calendar<'_>) -> PyResult<Tm> {
    let mut result = blank_tm();
    // SAFETY: the pointers address live records with the host time_t/tm ABI.
    // The Local variant carries the lock excluding x2's other timezone calls.
    let pointer = unsafe {
        match local {
            Calendar::Local { .. } => c_localtime(&raw const timestamp, &raw mut result),
            Calendar::Utc => c_gmtime(&raw const timestamp, &raw mut result),
        }
    };
    if pointer.is_null() {
        return Err(rt.raise(
            Exc::OverflowError,
            "timestamp out of range for platform time_t",
        ));
    }
    Ok(result)
}

/// A broken-down time (`struct tm`) as `_datetime` reads it.
pub(crate) struct BrokenDown {
    /// `tm_year + 1900`.
    pub(crate) year: i32,
    /// `tm_mon + 1`.
    pub(crate) month: i32,
    /// `tm_mday`.
    pub(crate) day: i32,
    /// `tm_hour`.
    pub(crate) hour: i32,
    /// `tm_min`.
    pub(crate) minute: i32,
    /// `tm_sec` (60 or 61 on a leap second).
    pub(crate) second: i32,
    /// `tm_gmtoff`: seconds east of UTC.
    pub(crate) gmtoff: i64,
    /// `tm_zone`, when asked for and present.
    pub(crate) zone: Option<CString>,
}

/// CPython's `_PyTime_localtime` (`local`) or `_PyTime_gmtime` of `timestamp`, with the zone
/// name copied when `zone` is set.
///
/// # Errors
/// `OverflowError` when the platform cannot represent the time.
pub(crate) fn broken_down(
    rt: &mut Rt,
    timestamp: i64,
    local: bool,
    zone: bool,
) -> PyResult<BrokenDown> {
    let timestamp = libc::time_t::from(timestamp);
    let (tm, name) = if local {
        let lock = lock_timezone();
        let tm = calendar(rt, timestamp, Calendar::Local { _lock: &lock })?;
        // SAFETY: the lock keeps a non-NULL libc name valid until it is copied.
        let name = (zone && !tm.zone.is_null())
            .then(|| unsafe { CStr::from_ptr(tm.zone) }.to_owned());
        (tm, name)
    } else {
        let tm = calendar(rt, timestamp, Calendar::Utc)?;
        // SAFETY: gmtime_r returns a NULL or permanently valid UTC name.
        let name = (zone && !tm.zone.is_null())
            .then(|| unsafe { CStr::from_ptr(tm.zone) }.to_owned());
        (tm, name)
    };
    Ok(BrokenDown {
        year: tm.year + 1900,
        month: tm.mon + 1,
        day: tm.mday,
        hour: tm.hour,
        minute: tm.min,
        second: tm.sec,
        gmtoff: i64::from(tm.gmtoff),
        zone: name,
    })
}

#[derive(Clone, Copy)]
enum Calendar<'a> {
    Local {
        _lock: &'a MutexGuard<'static, ()>,
    },
    Utc,
}

fn optional_timestamp(rt: &mut Rt, args: &[Value]) -> PyResult<libc::time_t> {
    if args.is_empty() || args[0].is_none() {
        return Ok(read_clock(rt, clock_id("CLOCK_REALTIME"))?.sec);
    }
    Ok(object_to_time_t(rt, args[0], Round::Floor)? as libc::time_t)
}

fn new_record(
    rt: &mut Rt,
    ty: Gc<objects::Type>,
    values: &[Value],
    zone: Value,
    offset: Value,
) -> PyResult<Value> {
    let mut all = [Value::NONE; 11];
    all[..9].copy_from_slice(values);
    all[9] = zone;
    all[10] = offset;
    structseq::new(rt, ty, &all)
}

fn record(rt: &mut Rt, tm: Tm, zone: Option<&CStr>) -> PyResult<Value> {
    let values = [
        i64::from(tm.year) + 1900,
        i64::from(tm.mon) + 1,
        i64::from(tm.mday),
        i64::from(tm.hour),
        i64::from(tm.min),
        i64::from(tm.sec),
        i64::from((tm.wday + 6) % 7),
        i64::from(tm.yday) + 1,
        i64::from(tm.isdst),
    ]
    .map(|value| Value::int(value).expect("calendar component"));
    let zone = if let Some(zone) = zone {
        super::locale::decode_locale_escaped(rt, zone.to_bytes())?
    } else {
        Value::NONE
    };
    let offset = int::from_i64(rt, tm.gmtoff as i64)?;
    // SAFETY: the runtime is embedded at offset zero of VmThread.
    let ty = unsafe { VmThread::from_rt(rt) }
        .registered_type(&STRUCT_TIME)
        .expect("time initialized");
    new_record(rt, ty, &values, zone, offset)
}

fn gmtime(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let timestamp = optional_timestamp(rt, args)?;
    let tm = calendar(rt, timestamp, Calendar::Utc)?;
    // SAFETY: gmtime_r returns a NULL or permanently valid UTC name.
    let zone = (!tm.zone.is_null()).then(|| unsafe { CStr::from_ptr(tm.zone) });
    record(rt, tm, zone)
}

fn local_calendar_with_zone(
    rt: &mut Rt,
    timestamp: libc::time_t,
) -> PyResult<(Tm, Option<CString>)> {
    let lock = lock_timezone();
    let mut tm = calendar(rt, timestamp, Calendar::Local { _lock: &lock })?;
    // SAFETY: the lock keeps the non-NULL libc name valid until we've copied it.
    let zone = (!tm.zone.is_null()).then(|| unsafe { CStr::from_ptr(tm.zone) }.to_owned());
    tm.zone = std::ptr::null();
    Ok((tm, zone))
}

fn localtime(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let timestamp = optional_timestamp(rt, args)?;
    let (tm, zone) = local_calendar_with_zone(rt, timestamp)?;
    record(rt, tm, zone.as_deref())
}

fn time_tuple(rt: &mut Rt, value: Value, name: &str) -> PyResult<Tm> {
    let Some(tuple) = Gc::<Tuple>::downcast(value) else {
        return Err(rt.raise(Exc::TypeError, "Tuple or struct_time argument required"));
    };
    if tuple::len(tuple) != 9 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{name}(): illegal time tuple argument"),
        ));
    }
    let mut components = [0_i32; 9];
    for (index, component) in components.iter_mut().enumerate() {
        let item = number::index(rt, tuple::item(tuple, index))?;
        *component = int::to_i64(item)
            .and_then(|n| i32::try_from(n).ok())
            .ok_or_else(|| {
                rt.raise(
                    Exc::OverflowError,
                    "Python int too large to convert to C long",
                )
            })?;
    }
    let [year, mon, mday, hour, min, sec, wday, yday, isdst] = components;
    let year = year
        .checked_sub(1900)
        .ok_or_else(|| rt.raise(Exc::OverflowError, "year out of range"))?;
    let mut result = blank_tm();
    result.year = year;
    result.mon = mon
        .checked_sub(1)
        .ok_or_else(|| rt.raise(Exc::OverflowError, "month out of range"))?;
    result.mday = mday;
    result.hour = hour;
    result.min = min;
    result.sec = sec;
    if wday < -1 {
        return Err(rt.raise(Exc::ValueError, "day of week out of range"));
    }
    result.wday = (wday % 7 + 1) % 7;
    result.yday = yday
        .checked_sub(1)
        .ok_or_else(|| rt.raise(Exc::OverflowError, "day of year out of range"))?;
    result.isdst = isdst;
    // A caller-owned CString supplies tm_zone during formatting; offsets are scalar.
    // SAFETY: the runtime is embedded in VmThread.
    if unsafe { VmThread::from_rt(rt) }.is_registered_exact(value, &STRUCT_TIME) {
        let key = intern::intern_static(rt, "tm_gmtoff")?;
        let offset = attribute::getattr(rt, value, key)?;
        result.gmtoff = if offset.is_none() {
            0
        } else {
            let offset = number::index(rt, offset)?;
            int::to_i64(offset)
                .and_then(|offset| c_long::try_from(offset).ok())
                .ok_or_else(|| {
                    rt.raise(
                        Exc::OverflowError,
                        "Python int too large to convert to C long",
                    )
                })?
        };
    }
    Ok(result)
}

fn mktime(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let mut tm = time_tuple(rt, value, "mktime")?;
    tm.wday = -1;
    let timestamp = {
        let _lock = lock_timezone();
        // SAFETY: tm is writable and the lock excludes other x2 timezone calls.
        unsafe { c_mktime(&raw mut tm) }
    };
    if timestamp == -1 && tm.wday == -1 {
        return Err(rt.raise(Exc::OverflowError, "mktime argument out of range"));
    }
    Ok(Value::from_f64(timestamp as f64))
}

fn validate_tm(rt: &mut Rt, tm: &mut Tm) -> PyResult<()> {
    for (name, value, minimum, maximum) in [
        ("month", tm.mon, -1, 11),
        ("day of month", tm.mday, 0, 31),
        ("hour", tm.hour, 0, 23),
        ("minute", tm.min, 0, 59),
        ("seconds", tm.sec, 0, 61),
        ("day of week", tm.wday, 0, 6),
        ("day of year", tm.yday, -1, 365),
    ] {
        if !(minimum..=maximum).contains(&value) {
            return Err(rt.raise(Exc::ValueError, format!("{name} out of range")));
        }
    }
    tm.mon = tm.mon.max(0);
    tm.mday = tm.mday.max(1);
    tm.yday = tm.yday.max(0);
    Ok(())
}

fn asctime_tm(rt: &mut Rt, mut tm: Tm) -> PyResult<Value> {
    validate_tm(rt, &mut tm)?;
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let year = i64::from(tm.year) + 1900;
    string::from_str(
        rt,
        &format!(
            "{} {} {:2} {:02}:{:02}:{:02} {year}",
            DAYS[tm.wday as usize], MONTHS[tm.mon as usize], tm.mday, tm.hour, tm.min, tm.sec
        ),
    )
}

fn asctime(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let tm = if args.is_empty() {
        let timestamp = optional_timestamp(rt, &[])?;
        let lock = lock_timezone();
        calendar(rt, timestamp, Calendar::Local { _lock: &lock })?
    } else {
        time_tuple(rt, args[0], "asctime")?
    };
    asctime_tm(rt, tm)
}

fn ctime(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let timestamp = optional_timestamp(rt, args)?;
    let tm = {
        let lock = lock_timezone();
        calendar(rt, timestamp, Calendar::Local { _lock: &lock })?
    };
    asctime_tm(rt, tm)
}

fn strftime(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(format) = Gc::<string::Str>::downcast(args[0]) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "strftime() argument 1 must be str, not {}",
                rt.type_name(args[0])
            ),
        ));
    };
    let (mut tm, mut zone_storage) = if args.len() < 2 {
        let timestamp = optional_timestamp(rt, &[])?;
        local_calendar_with_zone(rt, timestamp)?
    } else {
        (time_tuple(rt, args[1], "strftime")?, None)
    };
    validate_tm(rt, &mut tm)?;
    // SAFETY: the runtime belongs to a VmThread.
    vm::program::ensure_ctype_locale(unsafe { VmThread::from_rt(rt) });
    if args.len() == 2 {
        // SAFETY: the runtime belongs to a VmThread.
        if unsafe { VmThread::from_rt(rt) }.is_registered_exact(args[1], &STRUCT_TIME) {
            let key = intern::intern_static(rt, "tm_zone")?;
            let zone = attribute::getattr(rt, args[1], key)?;
            if let Some(zone) = Gc::<string::Str>::downcast(zone) {
                let mut bytes = string::encode(rt, zone, Value::MISSING, Value::MISSING)?;
                if let Some(length) = bytes.iter().position(|byte| *byte == 0) {
                    bytes.truncate(length);
                }
                zone_storage = Some(CString::new(bytes).expect("timezone excludes NUL"));
            } else if !zone.is_none() {
                return Err(rt.raise(Exc::TypeError, "bad argument type for built-in operation"));
            }
        }
    }
    // Ordinary tuples derive their timezone from tm_isdst, like CPython.
    if zone_storage.is_none() && tm.isdst >= 0 {
        let lock = lock_timezone();
        let mut normalized = tm;
        // SAFETY: the lock excludes other x2 timezone calls and normalized is writable.
        unsafe {
            c_tzset();
            c_mktime(&raw mut normalized);
        }
        zone_storage = Some(timezone_name(usize::from(tm.isdst > 0), &lock));
        tm.gmtoff = normalized.gmtoff;
    }
    if let Some(zone) = &zone_storage {
        tm.zone = zone.as_ptr();
    }
    let mut result = Vec::new();
    let mut segment = String::new();
    for point in string::code_points(format) {
        if point == 0 || (0xd800..=0xdfff).contains(&point) {
            append_strftime(&mut result, &mut segment, &tm);
            segment.clear();
            result.push(point);
        } else {
            segment.push(char::from_u32(point).expect("non-surrogate Python character"));
        }
    }
    append_strftime(&mut result, &mut segment, &tm);
    string::from_code_points(rt, &result)
}

fn append_strftime(result: &mut Vec<u32>, segment: &mut String, tm: &Tm) {
    if segment.is_empty() {
        return;
    }
    let maximum = 256 * segment.len();
    segment.push('\0');
    let mut local = [0_u8; 256];
    let mut heap = Vec::new();
    let mut capacity = local.len();
    loop {
        let buffer = if capacity == local.len() {
            &mut local[..]
        } else {
            &mut heap[..]
        };
        let length = {
            // libc strftime can itself call tzset.
            let _lock = lock_timezone();
            // SAFETY: segment is NUL-terminated, buffer is writable and tm
            // (including its owned timezone name) stays live throughout the call.
            unsafe {
                c_strftime(
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                    segment.as_ptr().cast(),
                    tm,
                )
            }
        };
        if length != 0 {
            result.extend(
                String::from_utf8_lossy(&buffer[..length])
                    .chars()
                    .map(u32::from),
            );
            break;
        }
        if capacity >= maximum {
            break;
        }
        capacity *= 2;
        heap.resize(capacity, 0_u8);
    }
    segment.pop();
}

fn strptime(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let name = intern::intern_static(rt, "_strptime")?;
    // SAFETY: native functions run inside VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let module = vm::import::import_name(
        vm,
        name,
        Value::NONE,
        Value::NONE,
        Value::NONE,
        Value::int(0).expect("zero"),
    )?;
    let key = intern::intern_static(&mut vm.rt, "_strptime_time")?;
    let function = attribute::getattr(&mut vm.rt, module, key)?;
    call::call(&mut vm.rt, function, args, Value::NONE)
}

fn clock_argument(rt: &mut Rt, value: Value) -> PyResult<c_int> {
    let value = number::index(rt, value)?;
    int::to_i64(value)
        .and_then(|n| i32::try_from(n).ok())
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C int",
            )
        })
}

fn clock_gettime(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let id = clock_argument(rt, value)?;
    clock_value(rt, id)
}

fn clock_gettime_ns(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let id = clock_argument(rt, value)?;
    clock_ns(rt, id)
}

fn clock_getres(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let id = clock_argument(rt, value)?;
    let mut ts = Timespec::default();
    // SAFETY: result is a writable host timespec.
    if unsafe { c_clock_getres(id, &raw mut ts) } != 0 {
        return Err(os_error(rt));
    }
    Ok(Value::from_f64(ts.sec as f64 + ts.nsec as f64 * 1e-9))
}

#[cfg(not(target_os = "emscripten"))]
fn set_clock(rt: &mut Rt, id: Value, ts: Timespec) -> PyResult<Value> {
    let id = clock_argument(rt, id)?;
    // SAFETY: ts has the host ABI and is readable for the call.
    if unsafe { c_clock_settime(id, &raw const ts) } != 0 {
        return Err(os_error(rt));
    }
    Ok(Value::NONE)
}

#[cfg(not(target_os = "emscripten"))]
fn clock_settime(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = object_to_ns(rt, args[1], 1_000_000_000, Round::Floor)?;
    set_clock(
        rt,
        args[0],
        Timespec {
            sec: value.div_euclid(1_000_000_000),
            nsec: value.rem_euclid(1_000_000_000),
        },
    )
}

#[cfg(not(target_os = "emscripten"))]
fn clock_settime_ns(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = number::index(rt, args[1])?;
    let value = int::to_i64(value).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C int64_t",
        )
    })?;
    set_clock(
        rt,
        args[0],
        Timespec {
            sec: value.div_euclid(1_000_000_000),
            nsec: value.rem_euclid(1_000_000_000),
        },
    )
}

fn get_clock_info(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let Some(name) = Gc::<string::Str>::downcast(value) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "get_clock_info() argument 1 must be str, not {}",
                rt.type_name(value)
            ),
        ));
    };
    let name = name.to_string();
    let (implementation, monotonic, adjustable, id) = match name.as_str() {
        "time" => (
            "clock_gettime(CLOCK_REALTIME)",
            false,
            true,
            "CLOCK_REALTIME",
        ),
        "monotonic" | "perf_counter" => (
            if cfg!(target_os = "macos") {
                "mach_absolute_time()"
            } else {
                "clock_gettime(CLOCK_MONOTONIC)"
            },
            true,
            false,
            "CLOCK_MONOTONIC",
        ),
        "process_time" => (
            "clock_gettime(CLOCK_PROCESS_CPUTIME_ID)",
            true,
            false,
            "CLOCK_PROCESS_CPUTIME_ID",
        ),
        "thread_time" => (
            "clock_gettime(CLOCK_THREAD_CPUTIME_ID)",
            true,
            false,
            "CLOCK_THREAD_CPUTIME_ID",
        ),
        _ => return Err(rt.raise(Exc::ValueError, "unknown clock")),
    };
    let resolution =
        if cfg!(target_os = "macos") && matches!(name.as_str(), "monotonic" | "perf_counter") {
            let (_, numer, denom) = monotonic_ticks(rt)?;
            Value::from_f64(f64::from(numer) / f64::from(denom) * 1e-9)
        } else {
            clock_getres(
                rt,
                Value::NONE,
                Value::int(i64::from(clock_id(id))).expect("clock"),
            )?
        };
    // SAFETY: the builtin runtime belongs to VmThread; the sys registry roots this type.
    let ty = unsafe { VmThread::from_rt(rt) }
        .registered_type(&crate::sys::NAMESPACE_TYPE)
        .expect("sys installed");
    let result = instance::new(rt, ty)?;
    let namespace = dict::new(rt)?;
    rt.fields(result)
        .expect("namespace fields")
        .set(rt, 0, namespace);
    let implementation = string::from_str(rt, implementation)?;
    for (name, value) in [
        ("implementation", implementation),
        ("monotonic", Value::from_bool(monotonic)),
        ("adjustable", Value::from_bool(adjustable)),
        ("resolution", resolution),
    ] {
        let key = intern::intern_static(rt, name)?;
        attribute::setattr(rt, result, key, value)?;
    }
    Ok(result)
}

fn timezone_values(rt: &mut Rt, module: Value) -> PyResult<()> {
    let now = read_clock(rt, clock_id("CLOCK_REALTIME"))?.sec;
    let (january, july, first, second) = {
        let lock = lock_timezone();
        // SAFETY: the lock excludes other x2 timezone calls and reads of tzname.
        unsafe { c_tzset() };
        let mut january = calendar(rt, now, Calendar::Local { _lock: &lock })?;
        january.mon = 0;
        january.mday = 1;
        january.hour = 0;
        january.min = 0;
        january.sec = 0;
        january.isdst = -1;
        let mut july = january;
        july.mon = 6;
        // SAFETY: both records are writable and the timezone lock is held.
        unsafe {
            c_mktime(&raw mut january);
            c_mktime(&raw mut july);
        }
        (january, july, timezone_name(0, &lock), timezone_name(1, &lock))
    };
    let standard = january.gmtoff.min(july.gmtoff);
    let summer = january.gmtoff.max(july.gmtoff);
    let daylight = january.isdst != july.isdst;
    for (name, value) in [
        ("timezone", -(standard as i64)),
        ("altzone", -(summer as i64)),
        ("daylight", i64::from(daylight)),
    ] {
        let value = int::from_i64(rt, value)?;
        crate::module::set(rt, module, name, value)?;
    }
    let first = super::locale::decode_locale_escaped(rt, first.to_bytes())?;
    let second = super::locale::decode_locale_escaped(rt, second.to_bytes())?;
    let names = tuple::from_slice(rt, &[first, second])?;
    crate::module::set(rt, module, "tzname", names)
}

fn tzset(rt: &mut Rt, module: Value) -> PyResult<Value> {
    timezone_values(rt, module)?;
    Ok(Value::NONE)
}

static STRUCT_FIELDS: &[StructSeqField] = &[
    StructSeqField::named("tm_year", Some("year, for example, 1993")),
    StructSeqField::named("tm_mon", Some("month of year, range [1, 12]")),
    StructSeqField::named("tm_mday", Some("day of month, range [1, 31]")),
    StructSeqField::named("tm_hour", Some("hours, range [0, 23]")),
    StructSeqField::named("tm_min", Some("minutes, range [0, 59]")),
    StructSeqField::named("tm_sec", Some("seconds, range [0, 61]")),
    StructSeqField::named("tm_wday", Some("day of week, range [0, 6], Monday is 0")),
    StructSeqField::named("tm_yday", Some("day of year, range [1, 366]")),
    StructSeqField::named(
        "tm_isdst",
        Some("1 if summer time is in effect, 0 if not, and -1 if unknown"),
    ),
    StructSeqField::named("tm_zone", Some("abbreviation of timezone name")),
    StructSeqField::named("tm_gmtoff", Some("offset from UTC in seconds")),
];

fn record_type(rt: &mut Rt) -> PyResult<Gc<objects::Type>> {
    structseq::new_type(
        rt,
        &structseq::StructSeqSpec {
            name: "struct_time",
            module: "time",
            doc: Some("The time value as returned by gmtime(), localtime(), and strptime()."),
            fields: STRUCT_FIELDS,
            n_in_sequence: 9,
            constructible: true,
        },
    )
}

/// How a `METH_VARARGS` function of CPython's `timemodule.c` reports a wrong argument count.
#[derive(Clone, Copy)]
enum Arity {
    /// `PyArg_ParseTuple`: `name() takes at most N arguments (M given)`.
    ParseTuple,
    /// `PyArg_UnpackTuple`: `name expected at most N arguments, got M`.
    UnpackTuple,
    /// No count check here (the Python function called with the arguments reports it).
    Unchecked,
}

/// Binds a `METH_VARARGS` call: keyword arguments are rejected with the plain function name
/// (`cfunction_call`), then the count is checked in the style of `arity`; `name` is the name
/// CPython's format string uses (`clock_settime_ns` reports `clock_settime`).
fn varargs<'a>(
    rt: &mut Rt,
    function: &str,
    name: &str,
    args: &'a [Value],
    names: Value,
    (min, max): (usize, usize),
    arity: Arity,
) -> PyResult<&'a [Value]> {
    if objects::Gc::<Tuple>::downcast(names).is_some_and(|names| objects::tuple::len(names) != 0) {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{function}() takes no keyword arguments"),
        ));
    }
    let given = args.len();
    if (min..=max).contains(&given) {
        return Ok(args);
    }
    let plural = |count: usize| if count == 1 { "" } else { "s" };
    let message = match arity {
        Arity::Unchecked => return Ok(args),
        Arity::ParseTuple if min == max => {
            format!(
                "{name}() takes exactly {min} argument{} ({given} given)",
                plural(min)
            )
        }
        Arity::ParseTuple if given < min => {
            format!(
                "{name}() takes at least {min} argument{} ({given} given)",
                plural(min)
            )
        }
        Arity::ParseTuple => {
            format!(
                "{name}() takes at most {max} argument{} ({given} given)",
                plural(max)
            )
        }
        Arity::UnpackTuple if given < min => {
            format!(
                "{name} expected at least {min} argument{}, got {given}",
                plural(min)
            )
        }
        Arity::UnpackTuple => {
            format!(
                "{name} expected at most {max} argument{}, got {given}",
                plural(max)
            )
        }
    };
    Err(rt.raise(Exc::TypeError, message))
}

macro_rules! varargs_function {
    ($wrapper:ident, $body:ident, $function:literal, $name:literal, $bounds:expr, $arity:expr) => {
        fn $wrapper(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
            let args = varargs(rt, $function, $name, args, names, $bounds, $arity)?;
            $body(rt, this, args)
        }
    };
}

/// Adapts a one-argument body to the varargs wrappers.
macro_rules! one_argument {
    ($adapter:ident, $body:ident) => {
        fn $adapter(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
            $body(rt, this, args.first().copied().unwrap_or(Value::NONE))
        }
    };
}

/// `pthread_getcpuclockid(thread_id)`: the CPU-time clock of a thread of this interpreter.
///
/// CPython hands any integer to `pthread_getcpuclockid(3)`, which glibc dereferences as a
/// `pthread_t`; only the idents of this interpreter's threads name a live thread here, any other
/// raises `OSError(ESRCH)`.
#[cfg(target_os = "linux")]
fn pthread_getcpuclockid(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = args.first().copied().unwrap_or(Value::NONE);
    if !(value.is_int_or_bool() || rt.has_type_flags(value, objects::TypeFlags::INT_SUBCLASS)) {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "pthread_getcpuclockid() argument 1 must be int, not {}",
                crate::stdlib::clinic::argument_type(rt, value)
            ),
        ));
    }
    // `unsigned long` with bitwise conversion (`k`): the low 64 bits.
    let id: libc::pthread_t = int::with_big(value, |integer| {
        let low = integer.iter_u64_digits().next().unwrap_or(0);
        if integer.sign() == num_bigint::Sign::Minus {
            low.wrapping_neg()
        } else {
            low
        }
    });
    // SAFETY: pthread_self has no preconditions.
    let current = unsafe { libc::pthread_self() };
    // SAFETY: native functions run only in a VmThread, whose Rt is its first field.
    if id != current && !unsafe { VmThread::from_rt(rt) }.is_thread_ident(id) {
        let error = std::io::Error::from_raw_os_error(libc::ESRCH);
        return Err(os_error_from(rt, &error));
    }
    let mut clock: libc::clockid_t = 0;
    // SAFETY: `id` is a live thread of this interpreter and `clock` is writable.
    let result = unsafe { libc::pthread_getcpuclockid(id, &raw mut clock) };
    if result != 0 {
        let error = std::io::Error::from_raw_os_error(result);
        return Err(os_error_from(rt, &error));
    }
    int::from_i64(rt, i64::from(clock))
}

#[cfg(target_os = "linux")]
varargs_function!(
    pthread_getcpuclockid_varargs,
    pthread_getcpuclockid,
    "pthread_getcpuclockid",
    "pthread_getcpuclockid",
    (1, 1),
    Arity::ParseTuple
);
one_argument!(clock_getres_one, clock_getres);
one_argument!(get_clock_info_one, get_clock_info);
varargs_function!(
    gmtime_varargs,
    gmtime,
    "gmtime",
    "gmtime",
    (0, 1),
    Arity::ParseTuple
);
varargs_function!(
    localtime_varargs,
    localtime,
    "localtime",
    "localtime",
    (0, 1),
    Arity::ParseTuple
);
varargs_function!(
    asctime_varargs,
    asctime,
    "asctime",
    "asctime",
    (0, 1),
    Arity::UnpackTuple
);
varargs_function!(
    ctime_varargs,
    ctime,
    "ctime",
    "ctime",
    (0, 1),
    Arity::ParseTuple
);
varargs_function!(
    strftime_varargs,
    strftime,
    "strftime",
    "strftime",
    (1, 2),
    Arity::ParseTuple
);
varargs_function!(
    strptime_varargs,
    strptime,
    "strptime",
    "strptime",
    (0, usize::MAX),
    Arity::Unchecked
);
varargs_function!(
    clock_getres_varargs,
    clock_getres_one,
    "clock_getres",
    "clock_getres",
    (1, 1),
    Arity::ParseTuple
);
varargs_function!(
    get_clock_info_varargs,
    get_clock_info_one,
    "get_clock_info",
    "get_clock_info",
    (1, 1),
    Arity::ParseTuple
);
#[cfg(not(target_os = "emscripten"))]
varargs_function!(
    clock_settime_varargs,
    clock_settime,
    "clock_settime",
    "clock_settime",
    (2, 2),
    Arity::ParseTuple
);
#[cfg(not(target_os = "emscripten"))]
varargs_function!(
    clock_settime_ns_varargs,
    clock_settime_ns,
    "clock_settime_ns",
    "clock_settime",
    (2, 2),
    Arity::ParseTuple
);

static METHODS: &[MethodDef] = &[
    MethodDef::method("time", NativeFn::NoArgs(time)),
    MethodDef::method("time_ns", NativeFn::NoArgs(time_ns)),
    MethodDef::method("monotonic", NativeFn::NoArgs(monotonic)),
    MethodDef::method("monotonic_ns", NativeFn::NoArgs(monotonic_ns)),
    MethodDef::method("perf_counter", NativeFn::NoArgs(monotonic)),
    MethodDef::method("perf_counter_ns", NativeFn::NoArgs(monotonic_ns)),
    MethodDef::method("process_time", NativeFn::NoArgs(process_time)),
    MethodDef::method("process_time_ns", NativeFn::NoArgs(process_time_ns)),
    MethodDef::method("thread_time", NativeFn::NoArgs(thread_time)),
    MethodDef::method("thread_time_ns", NativeFn::NoArgs(thread_time_ns)),
    MethodDef::method("sleep", NativeFn::OneArg(sleep)),
    MethodDef::method("gmtime", NativeFn::Keywords(gmtime_varargs)),
    MethodDef::method("localtime", NativeFn::Keywords(localtime_varargs)),
    MethodDef::method("mktime", NativeFn::OneArg(mktime)),
    MethodDef::method("asctime", NativeFn::Keywords(asctime_varargs)),
    MethodDef::method("ctime", NativeFn::Keywords(ctime_varargs)),
    MethodDef::method("strftime", NativeFn::Keywords(strftime_varargs)),
    MethodDef::method("strptime", NativeFn::Keywords(strptime_varargs)),
    MethodDef::method("get_clock_info", NativeFn::Keywords(get_clock_info_varargs)),
    MethodDef::method("clock_gettime", NativeFn::OneArg(clock_gettime)),
    MethodDef::method("clock_gettime_ns", NativeFn::OneArg(clock_gettime_ns)),
    MethodDef::method("clock_getres", NativeFn::Keywords(clock_getres_varargs)),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method("clock_settime", NativeFn::Keywords(clock_settime_varargs)),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method(
        "clock_settime_ns",
        NativeFn::Keywords(clock_settime_ns_varargs),
    ),
    MethodDef::method("tzset", NativeFn::NoArgs(tzset)),
    #[cfg(target_os = "linux")]
    MethodDef::method(
        "pthread_getcpuclockid",
        NativeFn::Keywords(pthread_getcpuclockid_varargs),
    ),
];

/// Creates the native `time` module and registers its struct-sequence type.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "time")?;
    let doc = string::from_str(
        &mut vm.rt,
        "This module provides various functions to manipulate time values.\n\nThere are two standard representations of time.  One is the number\nof seconds since the Epoch, in UTC (a.k.a. GMT).  It may be an integer\nor a floating-point number (to represent fractions of seconds).\nThe epoch is the point where the time starts, the return value of time.gmtime(0).\nIt is January 1, 1970, 00:00:00 (UTC) on all platforms.\n\nThe other representation is a tuple of 9 integers giving local time.\nThe tuple items are:\n  year (including century, e.g. 1998)\n  month (1-12)\n  day (1-31)\n  hours (0-23)\n  minutes (0-59)\n  seconds (0-59)\n  weekday (0-6, Monday is 0)\n  Julian day (day in the year, 1-366)\n  DST (Daylight Savings Time) flag (-1, 0 or 1)\nIf the DST flag is 0, the time is given in the regular time zone;\nif it is 1, the time is given in the DST time zone;\nif it is -1, mktime() should guess based on the date and time.\n",
    )?;
    crate::module::add(vm, module, "__doc__", doc)?;
    let ty = record_type(&mut vm.rt)?;
    vm.register_type(&STRUCT_TIME, ty);
    let type_value = ty.value(&vm.rt);
    crate::module::add(vm, module, "struct_time", type_value)?;
    for def in METHODS {
        crate::module::native(&mut vm.rt, module, def)?;
    }
    for &(name, id) in CLOCKS {
        crate::module::add(vm, module, name, Value::int(id).expect("clock identifier"))?;
    }
    crate::module::add(
        vm,
        module,
        "_STRUCT_TM_ITEMS",
        Value::int(11).expect("field count"),
    )?;
    timezone_values(&mut vm.rt, module)?;
    Ok(module)
}
