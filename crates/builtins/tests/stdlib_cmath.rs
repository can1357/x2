//! `cmath` against `CPython` 3.14.6: bit-exact results over a special-value matrix.
//!
//! By-design budget: three Match-driver interpreters. The matrix evaluates 21 functions
//! at 440 points (all pairs of 20 special and boundary values plus 40 generated ones),
//! `rect` over all pairs, `log` with six bases and `isclose`, hashing every result's
//! `float.hex` bits (NaN by sign) or exception into one oracle digest; the edge-case
//! program checks conversions, arity and errors; one small native-only program runs
//! under GC stress.

mod support;

use objects::dict::Dict;
use objects::{Gc, dict, intern};
use vm::{VmThread, call, function};

fn execute(gc_stress: bool, source: &str) {
    let mut interp = support::start(support::config(vm::Driver::Match, false, gc_stress));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm::import::register_native(vm, "cmath", builtins::stdlib::cmath::init);
    run(vm, source);
}

fn run(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<cmath test>");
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
fn special_value_matrix_is_bit_identical() {
    execute(false, MATRIX);
}

#[test]
fn conversions_arity_and_errors_match_cpython() {
    execute(false, CHECKS);
}

#[test]
fn native_results_survive_gc_stress() {
    execute(true, STRESS);
}

const MATRIX: &str = r"
import cmath, hashlib, struct
specials = [0.0, -0.0, float('inf'), -float('inf'), float('nan'), 5e-324, -1e-310, 2.0**-1022, 1e-8, 0.5, -0.5, 0.71, 1.0, -1.0, 1.73, 2.5, -3.0, 1e154, -1e300, 1.7976931348623157e308]
state = 7
def rand():
    global state
    state = (state * 6364136223846793005 + 1442695040888963407) % 2**64
    return ((state >> 11) / 2**53) * 10.0 - 5.0
randoms = [rand() for _ in range(80)]
points = [complex(a, b) for a in specials for b in specials] + [complex(randoms[i], randoms[i + 1]) for i in range(0, 80, 2)]
h = hashlib.sha256()
def bits(x):
    return x.hex() if x == x else ('nan' if struct.pack('<d', x)[7] < 128 else '-nan')
def put(result):
    if isinstance(result, complex):
        h.update((bits(result.real) + ',' + bits(result.imag) + ';').encode())
    elif isinstance(result, float):
        h.update((bits(result) + ';').encode())
    else:
        h.update((repr(result) + ';').encode())
def call(f, *args):
    try:
        put(f(*args))
    except Exception as e:
        put(type(e).__name__ + str(e))
names = ['acos', 'acosh', 'asin', 'asinh', 'atan', 'atanh', 'cos', 'cosh', 'exp', 'log', 'log10', 'sin', 'sinh', 'sqrt', 'tan', 'tanh', 'phase', 'polar', 'isfinite', 'isinf', 'isnan']
for name in names:
    f = getattr(cmath, name)
    for z in points:
        call(f, z)
for a in specials:
    for b in specials:
        call(cmath.rect, a, b)
for z in points[::7]:
    for base in (2, 10j, 0, 1, complex(0.5, -2), float('inf')):
        call(cmath.log, z, base)
for z in points[::5]:
    for w in points[::11]:
        call(cmath.isclose, z, w)
        call(lambda x, y: cmath.isclose(x, y, rel_tol=0.5, abs_tol=1e-3), z, w)
assert len(points) == 440
# The oracle's digest on each platform: its C math library and FMA contraction differ.
import sys
expected = {
    'darwin': '82f44c924c89b5050508ff7a12d98aae1e1bf0d0a9303e0681c41fd37a373386',
    'linux': '53ec370bbd8263f706be8f440f16bebb7085d29a6279a39f0b71fbc4c5985f0f',
}[sys.platform]
assert h.hexdigest() == expected, h.hexdigest()
";

const CHECKS: &str = r#"
import cmath
class C:
    def __complex__(self): return 5
class Good:
    def __complex__(self): return 1+2j
class F:
    def __float__(self): return 2.5
class I:
    def __index__(self): return 7
class Sub(complex): pass
def check(source, expected):
    try:
        actual = repr(eval(source))
    except BaseException as e:
        actual = type(e).__name__ + ': ' + str(e)
    assert actual == expected, (source, actual, expected)
check("cmath.sqrt('x')", 'TypeError: must be real number, not str')
check('cmath.sqrt(None)', 'TypeError: must be real number, not NoneType')
check('cmath.sqrt(C())', 'TypeError: C.__complex__() must return a complex, not int')
check('cmath.sqrt(Good())', '(1.272019649514069+0.7861513777574233j)')
check('cmath.sqrt(F())', '(1.5811388300841898+0j)')
check('cmath.sqrt(I())', '(2.6457513110645907+0j)')
check('cmath.sqrt(2**2000)', 'OverflowError: int too large to convert to float')
check('cmath.sqrt(Sub(4, 0))', '(2+0j)')
check('cmath.sqrt(True)', '(1+0j)')
check('cmath.sqrt()', 'TypeError: cmath.sqrt() takes exactly one argument (0 given)')
check('cmath.sqrt(1, 2)', 'TypeError: cmath.sqrt() takes exactly one argument (2 given)')
check('cmath.log()', 'TypeError: log expected at least 1 argument, got 0')
check('cmath.log(1, 2, 3)', 'TypeError: log expected at most 2 arguments, got 3')
check('cmath.log(0)', 'ValueError: math domain error')
check('cmath.log(0, 2)', '(-inf+nanj)')
check('cmath.log(2, 0)', 'ValueError: math domain error')
check('cmath.log(2, 1)', 'ValueError: math domain error')
check('cmath.log(8, 2)', '(3+0j)')
check("cmath.log(1j, 'x')", 'TypeError: must be real number, not str')
check('cmath.rect(1)', 'TypeError: rect expected 2 arguments, got 1')
check("cmath.rect('x', 1)", 'TypeError: must be real number, not str')
check("cmath.rect(1, float('inf'))", 'ValueError: math domain error')
check("cmath.rect(float('inf'), 1)", '(inf+infj)')
check('cmath.exp(1000)', 'OverflowError: math range error')
check("cmath.exp(complex(1, float('inf')))", 'ValueError: math domain error')
check('cmath.cosh(1000)', 'OverflowError: math range error')
check('cmath.sinh(complex(-1000, 1))', 'OverflowError: math range error')
check('cmath.atanh(1)', 'ValueError: math domain error')
check('cmath.atanh(-1)', 'ValueError: math domain error')
check('cmath.acos(2)', '-1.3169578969248166j')
check('cmath.polar(complex(1e308, 1e308))', '(1.4142135623730951e+308, 0.7853981633974483)')
check('cmath.polar(complex(1.7976931348623157e308, 1.7976931348623157e308))', 'OverflowError: math range error')
check('cmath.phase(-1)', '3.141592653589793')
check('cmath.phase(complex(-1, -0.0))', '-3.141592653589793')
check('cmath.isclose(1)', "TypeError: isclose() missing required argument 'b' (pos 2)")
check('cmath.isclose(1, 2, 3)', 'TypeError: isclose() takes exactly 2 positional arguments (3 given)')
check('cmath.isclose(1, foo=2)', "TypeError: isclose() missing required argument 'b' (pos 2)")
check('cmath.isclose(1, a=2)', "TypeError: isclose() missing required argument 'b' (pos 2)")
check('cmath.isclose(1, b=2, rel_tol=-1, foo=1)', "TypeError: isclose() got an unexpected keyword argument 'foo'")
check('cmath.isclose(1, 2, foo=1)', "TypeError: isclose() got an unexpected keyword argument 'foo'")
check('cmath.isclose(1, 2, rel_tol=-1)', 'ValueError: tolerances must be non-negative')
check("cmath.isclose(1, 2, abs_tol='x')", 'TypeError: must be real number, not str')
check('cmath.isclose(a=1, b=1.0000000001)', 'True')
check('cmath.isclose(1j, 1.01j, rel_tol=0.1)', 'True')
check("cmath.isclose(float('inf'), float('inf'))", 'True')
check("cmath.isclose(float('nan'), float('nan'))", 'False')
check('(cmath.pi, cmath.e, cmath.tau, cmath.inf, cmath.infj, repr(cmath.nan), repr(cmath.nanj))', "(3.141592653589793, 2.718281828459045, 6.283185307179586, inf, infj, 'nan', 'nanj')")
check('cmath.__doc__', "'This module provides access to mathematical functions for complex\\nnumbers.'")
check('cmath.isclose.__doc__', '\'Determine whether two complex numbers are close in value.\\n\\n  rel_tol\\n    maximum difference for being considered "close", relative to the\\n    magnitude of the input values\\n  abs_tol\\n    maximum difference for being considered "close", regardless of the\\n    magnitude of the input values\\n\\nReturn True if a is close in value to b, and False otherwise.\\n\\nFor the values to be considered close, the difference between them must\\nbe smaller than at least one of the tolerances.\\n\\n-inf, inf and NaN behave similarly to the IEEE 754 Standard.  That is,\\nNaN is not close to anything, even itself. inf and -inf are only close\\nto themselves.\'')
check('cmath.log.__text_signature__', "'($module, z, base=<unrepresentable>, /)'")
check('cmath.rect.__text_signature__', "'($module, r, phi, /)'")
check('cmath.isclose.__text_signature__', "'($module, /, a, b, *, rel_tol=1e-09, abs_tol=0.0)'")
check('cmath.sqrt.__doc__', "'Return the square root of z.'")
check("sorted(k for k in dir(cmath) if not k.startswith('__'))", "['acos', 'acosh', 'asin', 'asinh', 'atan', 'atanh', 'cos', 'cosh', 'e', 'exp', 'inf', 'infj', 'isclose', 'isfinite', 'isinf', 'isnan', 'log', 'log10', 'nan', 'nanj', 'phase', 'pi', 'polar', 'rect', 'sin', 'sinh', 'sqrt', 'tan', 'tanh', 'tau']")
"#;

const STRESS: &str = r"
import cmath
values = [cmath.sqrt(complex(i, -i)) for i in range(-20, 20)]
values += [cmath.log(complex(i + 0.5, 2), 1 + 1j) for i in range(20)]
values += [cmath.rect(2.0, i / 7) for i in range(20)]
assert len(values) == 80 and all(isinstance(v, complex) for v in values)
assert values[0] == cmath.sqrt(-20 + 20j)
assert cmath.polar(3 + 4j) == (5.0, 0.9272952180016122)
assert cmath.isclose(cmath.exp(cmath.log(2 + 3j)), 2 + 3j)
";
