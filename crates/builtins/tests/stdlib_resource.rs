//! `resource` limits and usage, against CPython 3.15.2.
//!
//! By-design budget: two Match-driver interpreters, one at a time (limits are process-wide
//! and restored): one program without GC stress, one native-only program under GC stress.

mod support;

use std::sync::Mutex;

use objects::{Gc, dict, intern};
use vm::{Driver, VmThread, call, function};

/// Serialises this target's interpreters: they change and restore process-wide resource limits.
static PROCESS: Mutex<()> = Mutex::new(());

fn interpreter(stress: bool) -> Box<vm::Interpreter> {
    let mut interp = support::start(support::config(Driver::Match, false, stress));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm::import::register_native(vm, "resource", builtins::stdlib::resource::init);
    interp
}

fn run(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<resource test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<dict::Dict>::exact(globals).expect("namespace");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("key");
    let main = intern::intern_static(&mut vm.rt, "__main__").expect("main");
    dict::setitem(&mut vm.rt, namespace, key, main).expect("module name");
    let builtins = vm.builtins();
    let function = function::new(vm, code, globals, builtins).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

/// Limits, usage, page size and CPython's exact errors.
#[test]
fn limits_round_trip_and_usage_matches_cpython() {
    let _guard = PROCESS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
import resource
assert resource.error is OSError, 'resource.error is OSError'
assert resource.RLIMIT_NOFILE >= 0 and resource.RUSAGE_SELF == 0 and (resource.RUSAGE_CHILDREN == -1), 'resource.RLIMIT_NOFILE >= 0 and resource.RUSAGE_SELF == 0 and resource.RUSAGE_CHILDREN == -1'
assert resource.RLIM_SAVED_CUR == resource.RLIM_SAVED_MAX == resource.RLIM_INFINITY > 0
soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
resource.setrlimit(resource.RLIMIT_NOFILE, (soft, hard))
assert (got := resource.getrlimit(resource.RLIMIT_NOFILE)) == (soft, hard), ('resource.getrlimit(resource.RLIMIT_NOFILE) == (soft, hard)', got)
core = resource.getrlimit(resource.RLIMIT_CORE)
resource.setrlimit(resource.RLIMIT_CORE, [0, core[1]])
assert (got := resource.getrlimit(resource.RLIMIT_CORE)) == (0, core[1]), ('resource.getrlimit(resource.RLIMIT_CORE) == (0, core[1])', got)
resource.setrlimit(resource.RLIMIT_CORE, core)
usage = resource.getrusage(resource.RUSAGE_SELF)
assert type(usage) is resource.struct_rusage and len(usage) == 16, 'type(usage) is resource.struct_rusage and len(usage) == 16'
assert isinstance(usage.ru_utime, float) and usage.ru_utime >= 0 and (usage.ru_maxrss > 0), 'isinstance(usage.ru_utime, float) and usage.ru_utime >= 0 and usage.ru_maxrss > 0'
assert (got := usage[2]) == usage.ru_maxrss, ('usage[2] == usage.ru_maxrss', got)
assert (got := len(resource.getrusage(resource.RUSAGE_CHILDREN))) == 16, ('len(resource.getrusage(resource.RUSAGE_CHILDREN)) == 16', got)
page = resource.getpagesize()
assert page > 0 and page & page - 1 == 0, 'page > 0 and page & (page - 1) == 0'
assert repr(resource.struct_rusage((1,) * 16)).startswith('resource.struct_rusage(ru_utime=1, '), "repr(resource.struct_rusage((1,) * 16)).startswith('resource.struct_rusage(ru_utime=1, ')"

def error(call, *args, **kwargs):
    try:
        call(*args, **kwargs)
    except Exception as e:
        return f'{type(e).__name__}: {e}'
    raise AssertionError(call)
assert (got := error(resource.getrlimit, 99)) == 'ValueError: invalid resource specified', ("error(resource.getrlimit, 99) == 'ValueError: invalid resource specified'", got)
assert (got := error(resource.getrlimit, -1)) == 'ValueError: invalid resource specified', ("error(resource.getrlimit, -1) == 'ValueError: invalid resource specified'", got)
assert (got := error(resource.getrlimit, 'x')) == "TypeError: 'str' object cannot be interpreted as an integer", ('error(resource.getrlimit, \'x\') == "TypeError: \'str\' object cannot be interpreted as an integer"', got)
assert (got := error(resource.getrlimit, 2 ** 40)) == 'OverflowError: Python int too large to convert to C int', ("error(resource.getrlimit, 2**40) == 'OverflowError: Python int too large to convert to C int'", got)
assert (got := error(resource.setrlimit, resource.RLIMIT_CORE, (1,))) == 'ValueError: expected a tuple of 2 integers', ("error(resource.setrlimit, resource.RLIMIT_CORE, (1,)) == 'ValueError: expected a tuple of 2 integers'", got)
assert (got := error(resource.setrlimit, resource.RLIMIT_CORE, 5)) == "TypeError: 'int' object is not iterable", ('error(resource.setrlimit, resource.RLIMIT_CORE, 5) == "TypeError: \'int\' object is not iterable"', got)
assert (got := error(resource.setrlimit, resource.RLIMIT_CORE, (-5, -5))) == 'ValueError: Cannot convert negative int', ("error(resource.setrlimit, resource.RLIMIT_CORE, (-5, -5)) == 'ValueError: Cannot convert negative int'", got)
assert (got := error(resource.setrlimit, resource.RLIMIT_CORE, (2 ** 64, 1))) == 'OverflowError: Python int too large to convert to C rlim_t', ("error(resource.setrlimit, resource.RLIMIT_CORE, (2**64, 1)) == 'OverflowError: Python int too large to convert to C rlim_t'", got)
assert (got := error(resource.setrlimit, 99, (1, 1))) == 'ValueError: invalid resource specified', ("error(resource.setrlimit, 99, (1, 1)) == 'ValueError: invalid resource specified'", got)
assert (got := error(resource.setrlimit, 1)) == 'TypeError: setrlimit expected 2 arguments, got 1', ("error(resource.setrlimit, 1) == 'TypeError: setrlimit expected 2 arguments, got 1'", got)
assert (got := error(resource.setrlimit, 1, (1, 1), x=1)) == 'TypeError: resource.setrlimit() takes no keyword arguments', ("error(resource.setrlimit, 1, (1, 1), x=1) == 'TypeError: resource.setrlimit() takes no keyword arguments'", got)
assert (got := error(resource.getrusage, 5)) == 'ValueError: invalid who parameter', ("error(resource.getrusage, 5) == 'ValueError: invalid who parameter'", got)
assert (got := error(resource.struct_rusage, (1,) * 15)) == 'TypeError: resource.struct_rusage() takes a 16-sequence (15-sequence given)', ("error(resource.struct_rusage, (1,) * 15) == 'TypeError: resource.struct_rusage() takes a 16-sequence (15-sequence given)'", got)
"#,
    );
}

/// `struct_rusage` and limit tuples built under GC stress.
#[test]
fn usage_records_survive_gc_stress() {
    let _guard = PROCESS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut interp = interpreter(true);
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import resource
for _ in range(3):
    usage = resource.getrusage(resource.RUSAGE_SELF)
    assert len(usage) == 16 and usage.ru_maxrss > 0, 'len(usage) == 16 and usage.ru_maxrss > 0'
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    resource.setrlimit(resource.RLIMIT_NOFILE, (soft, hard))
",
    );
}
