//! Oracle expectations from CPython 3.15.2 for native clocks and calendar records.

mod support;

use objects::dict;
use vm::{call, function};

// Budget by design: four interpreters, all Match/non-reentry. Two broad programs
// run without stress; only the small native-record and pending-poll tests stress GC.
// No driver matrix and no pure-Python stdlib imports under stress.
fn run(source: &str) {
    run_configured(source, support::config(vm::Driver::Match, false, false));
}

fn run_configured(source: &str, config: vm::VmConfig) {
    let mut interp = support::start(config);
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm::import::register_native(vm, "time", builtins::stdlib::time::init);
    vm::import::register_native(vm, "_thread", builtins::stdlib::thread::init);
    let unit = support::compile(vm, source, "<time test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let builtins = vm.builtins();
    let function = function::new(vm, code, globals, builtins).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn native_record_roots_under_gc_stress() {
    run_configured(
        r"
import sys, time
# gmtime's zone name is the C library's: 'UTC' on macOS, 'GMT' with glibc (CPython alike).
GMT_ZONE = 'GMT' if sys.platform == 'linux' else 'UTC'
s = time.gmtime(0)
t = time.struct_time(tuple(s), {'tm_zone': 'UTC', 'tm_gmtoff': 3600})
info = time.get_clock_info('monotonic')
assert time.strftime('%Y-%m-%d %Z', t) == '1970-01-01 UTC'
assert t.tm_gmtoff == 3600
assert s.tm_zone == GMT_ZONE
assert info.monotonic is True
assert info.resolution > 0
",
        support::config(vm::Driver::Match, false, true),
    );
}

#[test]
fn clocks_and_calendar_records() {
    run(r"
import sys, time
# gmtime's zone name is the C library's: 'UTC' on macOS, 'GMT' with glibc (CPython alike).
GMT_ZONE = 'GMT' if sys.platform == 'linux' else 'UTC'
assert isinstance(time.time(), float)
assert isinstance(time.time_ns(), int)
assert abs(time.time_ns() / 1_000_000_000 - time.time()) < 1
for clock in (time.monotonic, time.perf_counter, time.process_time, time.thread_time):
    assert isinstance(clock(), float)
    assert clock() <= clock()
for clock in (time.monotonic_ns, time.perf_counter_ns, time.process_time_ns, time.thread_time_ns):
    assert isinstance(clock(), int)
    assert clock() <= clock()
for name in ('time', 'monotonic', 'perf_counter', 'process_time', 'thread_time'):
    info = time.get_clock_info(name)
    assert info.resolution > 0
    assert info.monotonic is (name != 'time')
    assert info.adjustable is (name == 'time')
    assert isinstance(info.implementation, str)
for clock in (time.CLOCK_REALTIME, time.CLOCK_MONOTONIC, time.CLOCK_PROCESS_CPUTIME_ID, time.CLOCK_THREAD_CPUTIME_ID):
    assert isinstance(time.clock_gettime(clock), float)
    assert isinstance(time.clock_gettime_ns(clock), int)
    assert time.clock_getres(clock) > 0
assert time.sleep(0) is None
assert time.sleep(0.001) is None
s = time.gmtime(0)
assert isinstance(s, tuple)
assert type(s) is time.struct_time
assert tuple(s) == (1970, 1, 1, 0, 0, 0, 3, 1, 0)
assert s.tm_zone == GMT_ZONE
assert s.tm_gmtoff == 0
assert repr(s) == 'time.struct_time(tm_year=1970, tm_mon=1, tm_mday=1, tm_hour=0, tm_min=0, tm_sec=0, tm_wday=3, tm_yday=1, tm_isdst=0)'
assert time.struct_time.n_fields == 11
assert time.struct_time.n_sequence_fields == 9
assert time.struct_time.n_unnamed_fields == 0
assert time.struct_time.__match_args__ == ('tm_year', 'tm_mon', 'tm_mday', 'tm_hour', 'tm_min', 'tm_sec', 'tm_wday', 'tm_yday', 'tm_isdst')
t = time.struct_time(tuple(s), {'tm_zone': GMT_ZONE, 'tm_gmtoff': 0})
assert t == s
assert hash(t) == hash(s)
assert t.tm_zone == GMT_ZONE
assert t.tm_gmtoff == 0
assert len(t) == 9
assert time.struct_time(tuple(s)).tm_zone is None
assert time.struct_time(tuple(s) + ('UTC', 3600)).tm_gmtoff == 3600
assert time.gmtime(-0.1).tm_sec == 59
assert time.asctime(s) == 'Thu Jan  1 00:00:00 1970'
assert time.strftime('%Y-%m-%d %H:%M:%S %j %w %Z', s) == '1970-01-01 00:00:00 001 4 ' + GMT_ZONE
assert time.strftime('a\0b\ud800%Y', s) == 'a\0b\ud8001970'
assert time.strftime('%Z', time.struct_time(tuple(s) + ('a\0b', 0))) == 'a'
try:
    time.strftime('%Z', time.struct_time(tuple(s) + (123, 0)))
except TypeError as error:
    assert str(error) == 'bad argument type for built-in operation'
else:
    raise AssertionError('TypeError expected')
assert abs(time.mktime(time.localtime(0))) < 1
assert time.ctime(0) == time.asctime(time.localtime(0))
assert isinstance(time.timezone, int)
assert isinstance(time.altzone, int)
assert time.daylight in (0, 1)
assert len(time.tzname) == 2
assert time.tzset() is None
");
}

#[test]
fn sleep_services_a_pending_vm_exception() {
    let mut interp = support::start(support::config(vm::Driver::Match, false, true));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let module = builtins::stdlib::time::init(vm).expect("time module");
    let key = objects::intern::intern_static(&mut vm.rt, "sleep").expect("sleep name");
    let sleep = objects::attribute::getattr(&mut vm.rt, module, key).expect("sleep function");
    let class = vm
        .rt
        .ty(objects::BuiltinType::KeyboardInterrupt)
        .value(&vm.rt);
    let exception =
        objects::call::call(&mut vm.rt, class, &[], abi::Value::NONE).expect("exception");
    vm.request_async_exception(exception);
    assert!(
        objects::call::call(
            &mut vm.rt,
            sleep,
            &[abi::Value::from_f64(1.0)],
            abi::Value::NONE
        )
        .is_err()
    );
    assert!(vm.rt.pending_matches(objects::Exc::KeyboardInterrupt));
}

#[test]
fn argument_errors_and_strptime_delegation() {
    run(r"
import time
def check(function, argument, kind, message):
    try:
        function(argument)
    except kind as error:
        assert str(error) == message, str(error)
    else:
        raise AssertionError('exception expected')
check(time.sleep, -1, ValueError, 'sleep length must be non-negative')
check(time.sleep, 'x', TypeError, 'must be real number, not str')
check(time.sleep, float('nan'), ValueError, 'Invalid value NaN (not a number)')
check(time.sleep, 1e10, OverflowError, 'timestamp out of range for C PyTime_t')
check(time.gmtime, 'x', TypeError, 'must be real number, not str')
check(time.localtime, None.__class__, TypeError, 'must be real number, not type')
check(time.gmtime, 2**80, OverflowError, 'timestamp out of range for platform time_t')
check(time.ctime, 1e300, OverflowError, 'timestamp out of range for platform time_t')
check(lambda value: time.clock_settime(time.CLOCK_REALTIME, value), 'x', TypeError, 'must be real number, not str')
check(lambda value: time.clock_settime_ns(time.CLOCK_REALTIME, value), 2**80, OverflowError, 'Python int too large to convert to C int64_t')
class Seconds:
    def __float__(self):
        return 0.0
assert time.sleep(Seconds()) is None and time.gmtime(Seconds()).tm_year == 1970
check(time.gmtime, float('nan'), ValueError, 'Invalid value NaN (not a number)')
check(time.mktime, (1,) * 8, TypeError, 'mktime(): illegal time tuple argument')
try:
    time.clock_gettime(-1)
except OSError as error:
    assert error.errno == 22
else:
    raise AssertionError('OSError expected')
check(time.asctime, None, TypeError, 'Tuple or struct_time argument required')
check(time.get_clock_info, 'missing', ValueError, 'unknown clock')
try:
    time.clock_gettime(-1)
except OSError as error:
    assert error.errno == 22
else:
    raise AssertionError('OSError expected')
s = time.strptime('2024-02-29 12:34:56 +0130', '%Y-%m-%d %H:%M:%S %z')
assert tuple(s) == (2024, 2, 29, 12, 34, 56, 3, 60, -1)
assert s.tm_gmtoff == 5400
try:
    time.strptime('2023-02-29', '%Y-%m-%d')
except ValueError as error:
    assert str(error) == 'day 29 must be in range 1..28 for month 2 in year 2023'
else:
    raise AssertionError('ValueError expected')
");
}
