//! `datetime` reprs as CPython 3.15.2's C accelerator prints them (`fold=1` before
//! `tzinfo=`), which x2's native `_datetime` installs over the `_pydatetime` types.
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

const PROGRAM: &str = r"import datetime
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
";
