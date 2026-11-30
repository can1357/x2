//! x2's native `_datetime` against CPython 3.15.2's C accelerator: reprs (`fold=1` before
//! `tzinfo=`), pickled `data` bytes, subclass attribute names, arithmetic edge cases.
//!
//! By-design budget: one Match-driver interpreter, no GC stress.

mod support;

use objects::{Gc, dict, intern};
use vm::{Driver, call, function};

#[test]
fn datetime_repr_matches_the_c_accelerator() {
    let mut interp = support::start(support::config(Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let unit = support::compile(vm, PROGRAM, "<datetime test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<dict::Dict>::exact(globals).expect("dict");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("key");
    let name = intern::intern_static(&mut vm.rt, "__main__").expect("name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("module name");
    let builtins = vm.builtins();
    let function = function::new(vm, code, globals, builtins).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

const PROGRAM: &str = r#"import datetime
tz = datetime.timezone.utc
assert repr(datetime.datetime(2020, 5, 17, 10, 30, 0, 65536, tzinfo=tz, fold=1)) == 'datetime.datetime(2020, 5, 17, 10, 30, 0, 65536, fold=1, tzinfo=datetime.timezone.utc)'
assert repr(datetime.datetime(2020, 5, 17, 10, 30, fold=1)) == 'datetime.datetime(2020, 5, 17, 10, 30, fold=1)'
assert repr(datetime.datetime(2020, 5, 17, 10, 30, 5, tzinfo=tz)) == 'datetime.datetime(2020, 5, 17, 10, 30, 5, tzinfo=datetime.timezone.utc)'
assert repr(datetime.datetime(2020, 5, 17)) == 'datetime.datetime(2020, 5, 17, 0, 0)'
assert repr(datetime.datetime(2020, 5, 17, 0, 0, 0, 7)) == 'datetime.datetime(2020, 5, 17, 0, 0, 0, 7)'
class Stamp(datetime.datetime):
    pass
assert repr(Stamp(2020, 1, 1, tzinfo=tz, fold=1)) == 'Stamp(2020, 1, 1, 0, 0, fold=1, tzinfo=datetime.timezone.utc)'
assert repr(datetime.time(1, 2, tzinfo=tz, fold=1)) == 'datetime.time(1, 2, tzinfo=datetime.timezone.utc, fold=1)'
d = datetime.datetime(2000, 1, 1, fold=1)
assert d.__reduce_ex__(4) == (datetime.datetime, (b'\x07\xd0\x81\x01\x00\x00\x00\x00\x00\x00',))
assert d.__reduce_ex__(3) == (datetime.datetime, (b'\x07\xd0\x01\x01\x00\x00\x00\x00\x00\x00',))
assert datetime.datetime(*d.__reduce_ex__(4)[1]).fold == 1
assert datetime.time(1, fold=1, tzinfo=tz).__reduce_ex__(4) == (datetime.time, (b'\x81\x00\x00\x00\x00\x00', tz))
assert datetime.date.max.__reduce__() == (datetime.date, (b"'\x0f\x0c\x1f",))
assert datetime.timedelta(hours=1).__reduce__() == (datetime.timedelta, (0, 3600, 0))
class Stamp2(datetime.datetime):
    @property
    def _year(self):
        return 'shadow'
s = Stamp2(2020, 5, 17)
assert s._year == 'shadow' and s.year == 2020
assert type(s + datetime.timedelta(days=1)) is Stamp2
assert datetime.timedelta(0) is datetime.timedelta(1) - datetime.timedelta(1)
assert hash(datetime.timedelta(1)) == hash((1, 0, 0))
assert datetime.time.resolution is not datetime.timedelta.resolution is not datetime.datetime.resolution
assert datetime.timedelta(1) * 0.5 == datetime.timedelta(hours=12)
assert datetime.timedelta(microseconds=5) * 0.5 == datetime.timedelta(microseconds=2)
assert datetime.timedelta(microseconds=-0.5) == datetime.timedelta(0)
assert str(datetime.timedelta(-1, 5, 7)) == '-1 day, 0:00:05.000007'
assert str(datetime.timezone(datetime.timedelta(hours=-1, microseconds=1))) == 'UTC-00:59:59.999999'
assert datetime.date(2000, 1, 1).isocalendar() == (1999, 52, 6)
assert repr(datetime.date(2000, 1, 1).isocalendar()) == 'datetime.IsoCalendarDate(year=1999, week=52, weekday=6)'
assert datetime.date(2000, 1, 1) != datetime.datetime(2000, 1, 1)
assert datetime.datetime(2000, 1, 1, tzinfo=tz).timestamp() == 946684800.0
def message(f):
    try:
        f()
    except Exception as e:
        return f'{type(e).__name__}: {e}'
assert message(lambda: datetime.date(1, 2, 3, 4)) == 'TypeError: date() takes at most 3 arguments (4 given)'
assert message(lambda: datetime.timezone(1)) == "TypeError: timezone() argument 'offset' must be datetime.timedelta, not int"
assert message(lambda: datetime.datetime.max + datetime.timedelta(1)) == 'OverflowError: date value out of range'
assert message(lambda: datetime.timedelta(1e9)) == 'OverflowError: days=1000000000; must have magnitude <= 999999999'
assert message(lambda: datetime.datetime(2000, 1, 1) < datetime.datetime(2000, 1, 1, tzinfo=tz)) == "TypeError: can't compare offset-naive and offset-aware datetimes"
"#;
