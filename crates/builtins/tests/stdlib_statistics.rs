//! `_statistics` against `CPython` 3.15.2: `_normal_dist_inv_cdf` bit for bit.
//!
//! By-design budget: three Match-driver interpreters. The grid covers 1063 probabilities
//! (both tails, both branch boundaries, subnormal) under three (mu, sigma) pairs, hashing
//! `float.hex` of each result into one oracle digest; the edge-case program checks
//! errors, arity and the stdlib `statistics.NormalDist` path; one tiny native-only
//! program runs under GC stress.

mod support;

use objects::dict::Dict;
use objects::{Gc, dict, intern};
use vm::{VmThread, call, function};

fn execute(gc_stress: bool, source: &str) {
    let mut interp = support::start(support::config(vm::Driver::Match, false, gc_stress));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm::import::register_native(vm, "_statistics", builtins::stdlib::statistics::init);
    run(vm, source);
}

fn run(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<statistics test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::exact(globals).expect("dict");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("name key");
    let name = intern::intern_static(&mut vm.rt, "__main__").expect("module name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("module name");
    let func = function::new(vm, code, globals, vm.builtins()).expect("function");
    call::run_with_locals(vm, func, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn inverse_cdf_grid_is_bit_identical() {
    execute(false, MATRIX);
}

#[test]
fn errors_and_normal_dist_match_cpython() {
    execute(false, CHECKS);
}

#[test]
fn native_results_survive_gc_stress() {
    execute(true, STRESS);
}

const MATRIX: &str = r"
import hashlib, statistics
from _statistics import _normal_dist_inv_cdf as f
h = hashlib.sha256()
ps = [i / 1000 for i in range(1, 1000)] + [10.0 ** -k for k in range(1, 300, 7)] + [1 - 10.0 ** -k for k in range(1, 16)] + [0.075, 0.925, 0.0749999, 0.9250001, 5e-324, 1e-300]
for p in ps:
    for mu, sigma in ((0.0, 1.0), (3.5, 0.25), (-100.0, 17.0)):
        h.update(f(p, mu, sigma).hex().encode() + b';')
assert len(ps) == 1063
assert h.hexdigest() == '1f9da6f6260b48c6c16f479dc17034baba1b05a6d16fcb0f15ce8a56354f9da7', h.hexdigest()
";

const CHECKS: &str = r#"
import statistics
from _statistics import _normal_dist_inv_cdf as f
class F:
    def __float__(self): return 0.25
def check(source, expected):
    try:
        actual = repr(eval(source))
    except BaseException as e:
        actual = type(e).__name__ + ': ' + str(e)
    assert actual == expected, (source, actual, expected)
check('f(0, 0, 1)', 'ValueError: inv_cdf undefined for these parameters')
check('f(1, 0, 1)', 'ValueError: inv_cdf undefined for these parameters')
check('f(-0.5, 0, 1)', 'ValueError: inv_cdf undefined for these parameters')
check("f(float('nan'), 0, 1)", 'nan')
check('f(0.5, 0, 1)', '0.0')
check('f(0.3, 2, 3)', '0.42679846187587767')
check('f(F(), 0, 1)', '-0.6744897501960817')
check('f(1, 0)', 'TypeError: _normal_dist_inv_cdf expected 3 arguments, got 2')
check('f(0.5, 0, 1, 2)', 'TypeError: _normal_dist_inv_cdf expected 3 arguments, got 4')
check("f('x', 0, 1)", 'TypeError: must be real number, not str')
check('f(0.5, 0, None)', 'TypeError: must be real number, not NoneType')
check('f(p=0.5, mu=0, sigma=1)', 'TypeError: _statistics._normal_dist_inv_cdf() takes no keyword arguments')
check('statistics.NormalDist(10, 2).inv_cdf(0.9)', '12.563103131089202')
check('statistics.NormalDist().inv_cdf(0.0001)', '-3.71901648545568')
check('statistics.NormalDist(5, 3).quantiles(4)', '[2.9765307494117548, 5.0, 7.023469250588245]')
check('f.__doc__', 'None')
check('f.__text_signature__', "'($module, p, mu, sigma, /)'")
"#;

const STRESS: &str = r"
from _statistics import _normal_dist_inv_cdf as f
values = [f(i / 64, float(i), 2.0) for i in range(1, 64)]
garbage = [[object()] for _ in range(10)]
assert values[31] == 32.0 and values[0] < values[62]
";
