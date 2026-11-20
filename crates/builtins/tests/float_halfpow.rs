//! Half-integer float powers (ADR 0160): `x ** c` is correctly rounded through every entry
//! (`**`, `pow`, `float.__pow__`, `math.pow`, an int base, a run-time exponent), and
//! `float.__pow__`'s special cases are CPython 3.15.2's.
//!
//! By-design budget: one Match-driver interpreter, no GC stress.

mod support;

use objects::{Gc, dict, intern};
use vm::{Driver, call, function};

#[test]
fn half_integer_powers_are_exact_and_special_cases_are_cpythons() {
    let mut interp = support::start(support::config(Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let unit = support::compile(vm, SOURCE, "<half power test>");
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

/// The vectors are `(x, n, x ** (n / 2) correctly rounded)`, computed by integer arithmetic
/// (`fractions.Fraction` powers, `math.isqrt` at 121 bits); the special cases are CPython
/// 3.15.2's results.
const SOURCE: &str = r#"import math
VECTORS = [
    ('0x1.0000000000000p-900', 1, '0x1.0000000000000p-450'),
    ('0x1.0000000000000p+2', 1, '0x1.0000000000000p+1'),
    ('0x1.2000000000000p+3', 1, '0x1.8000000000000p+1'),
    ('0x1.f9f6e4990f227p+4', 1, '0x1.67e600b234626p+2'),
    ('0x1.59f9da96c10d1p+171', 1, '0x1.a4e132eaf5ee1p+85'),
    ('0x1.09ecc746e0e65p+11', 1, '0x1.70fd6b05edaefp+5'),
    ('0x1.0000000000000p+0', -1, '0x1.0000000000000p+0'),
    ('0x1.0000000000000p-2', -1, '0x1.0000000000000p+1'),
    ('0x1.999999999999ap-4', -1, '0x1.94c583ada5b52p+1'),
    ('0x1.47d4bf7a4cf52p-660', -1, '0x1.c471aec694028p+329'),
    ('0x1.06383da950e2ap+12', -1, '0x1.f9e43285d8f47p-7'),
    ('0x1.ffffffffffffap-1', -1, '0x1.0000000000002p+0'),
    ('0x1.0000000000000p-600', 3, '0x1.0000000000000p-900'),
    ('0x1.0000000000000p+2', 3, '0x1.0000000000000p+3'),
    ('0x1.2000000000000p+3', 3, '0x1.b000000000000p+4'),
    ('0x1.f9f6e4990f227p+4', 3, '0x1.63a7e7e21d783p+7'),
    ('0x1.f06a0017e9a58p-189', 3, '0x1.e8ccc83643e4ap-283'),
    ('0x1.21f1f98366bf6p+13', 3, '0x1.b4625531cfd84p+19'),
    ('0x1.0000000000003p+0', 3, '0x1.0000000000005p+0'),
    ('0x1.0000000000000p+600', -3, '0x1.0000000000000p-900'),
    ('0x1.0000000000000p+1', -3, '0x1.6a09e667f3bcdp-2'),
    ('0x1.4000000000000p+3', -3, '0x1.030dc4ea03a72p-5'),
    ('0x1.2e65146e97bb6p-442', -3, '0x1.8ecfe67eb1a64p+662'),
    ('0x1.ba516945733fbp+12', -3, '0x1.c2e07b36d9769p-20'),
    ('0x1.ffffffffffffep-1', -3, '0x1.0000000000002p+0'),
    ('0x1.ffffffffffff2p-1', -3, '0x1.000000000000bp+0'),
    ('0x1.0000000000000p+0', 5, '0x1.0000000000000p+0'),
    ('0x1.0000000000000p-2', 5, '0x1.0000000000000p-5'),
    ('0x1.999999999999ap-4', 5, '0x1.9e7c6e43390b8p-9'),
    ('0x1.f42015169501cp+194', 5, '0x1.556925cf5e0ccp+487'),
    ('0x1.6e7023cb87f20p+12', 5, '0x1.39c5206a4c47dp+31'),
    ('0x1.fffffffffffffp-1', 5, '0x1.ffffffffffffep-1'),
    ('0x1.0000000000000p-360', -5, '0x1.0000000000000p+900'),
    ('0x1.0000000000000p+2', -5, '0x1.0000000000000p-5'),
    ('0x1.2000000000000p+3', -5, '0x1.0db20a88f4696p-8'),
    ('0x1.f9f6e4990f227p+4', -5, '0x1.74eea61c12624p-13'),
    ('0x1.2ffc4350e6832p+185', -5, '0x1.d74077fd03592p-464'),
    ('0x1.dc951ba610160p+12', -5, '0x1.b118b8d514f99p-33'),
    ('0x1.ffffffffffff6p-1', -5, '0x1.000000000000dp+0'),
    ('0x1.0000000000000p+257', 7, '0x1.6a09e667f3bcdp+899'),
    ('0x1.0000000000000p+1', 7, '0x1.6a09e667f3bcdp+3'),
    ('0x1.4000000000000p+3', 7, '0x1.8b48e29793d2fp+11'),
    ('0x1.9c1dcba3c7b52p+135', 7, '0x1.df192eaee2e0ap+474'),
    ('0x1.e4d52714344abp+12', 7, '0x1.2b25151733ec4p+45'),
    ('0x1.0000000000001p+0', 7, '0x1.0000000000004p+0'),
    ('0x1.ffffffffffffdp-1', 7, '0x1.ffffffffffff6p-1'),
    ('0x1.0000000000000p+0', -7, '0x1.0000000000000p+0'),
    ('0x1.0000000000000p-2', -7, '0x1.0000000000000p+7'),
    ('0x1.999999999999ap-4', -7, '0x1.8b48e29793d2dp+11'),
    ('0x1.1cc50d756d940p-229', -7, '0x1.f2c3f8e7d66bfp+800'),
    ('0x1.ac378685cadabp+12', -7, '0x1.5255ae6e081e6p-45'),
    ('0x1.ffffffffffffap-1', -7, '0x1.000000000000bp+0'),
    ('0x1.0000000000000p-200', 9, '0x1.0000000000000p-900'),
    ('0x1.0000000000000p+2', 9, '0x1.0000000000000p+9'),
    ('0x1.2000000000000p+3', 9, '0x1.338c000000000p+14'),
    ('0x1.f9f6e4990f227p+4', 9, '0x1.5739d501f2fd1p+22'),
    ('0x1.7508271f7e687p-149', 9, '0x1.ec93039580fafp-669'),
    ('0x1.ae52a8218cc87p+12', 9, '0x1.4b3de4965d8cep+57'),
    ('0x1.0000000000003p+0', 9, '0x1.000000000000ep+0'),
    ('0x1.0000000000000p+200', -9, '0x1.0000000000000p-900'),
    ('0x1.0000000000000p+1', -9, '0x1.6a09e667f3bcdp-5'),
    ('0x1.4000000000000p+3', -9, '0x1.09456549be1bdp-15'),
    ('0x1.98fb44fedfd3ap-120', -9, '0x1.f17a2b722699ap+536'),
    ('0x1.109d805d99877p+12', -9, '0x1.81cf871bb9245p-55'),
    ('0x1.ffffffffffffep-1', -9, '0x1.0000000000005p+0'),
    ('0x1.ffffffffffff2p-1', -9, '0x1.0000000000020p+0'),
    ('0x1.0000000000000p+0', 11, '0x1.0000000000000p+0'),
    ('0x1.0000000000000p-2', 11, '0x1.0000000000000p-11'),
    ('0x1.999999999999ap-4', 11, '0x1.a86f0875fcf97p-19'),
    ('0x1.b58f3901b2b40p-16', 11, '0x1.3124bc487ae96p-84'),
    ('0x1.0f69b1c3e4dd9p+12', 11, '0x1.61177be1b84a4p+66'),
    ('0x1.fffffffffffffp-1', 11, '0x1.ffffffffffffbp-1'),
    ('0x1.0000000000000p-163', -11, '0x1.6a09e667f3bcdp+896'),
    ('0x1.0000000000000p+2', -11, '0x1.0000000000000p-11'),
    ('0x1.2000000000000p+3', -11, '0x1.7ad4dd48a0b5bp-18'),
    ('0x1.f9f6e4990f227p+4', -11, '0x1.827021d36920cp-28'),
    ('0x1.d14b1c1a2bea1p-33', -11, '0x1.b13d020e23e59p+176'),
    ('0x1.65a06855d4781p+11', -11, '0x1.cc93544459002p-64'),
    ('0x1.ffffffffffff6p-1', -11, '0x1.000000000001cp+0'),
    ('0x1.0000000000000p+138', 13, '0x1.0000000000000p+897'),
    ('0x1.0000000000000p+1', 13, '0x1.6a09e667f3bcdp+6'),
    ('0x1.4000000000000p+3', 13, '0x1.82052d48065c0p+21'),
    ('0x1.6b91ddd327de1p-45', 13, '0x1.ba83470cee0e2p-290'),
    ('0x1.03afb2c307a7fp+13', 13, '0x1.8d4bc5760e80cp+84'),
    ('0x1.0000000000001p+0', 13, '0x1.0000000000007p+0'),
    ('0x1.ffffffffffffdp-1', 13, '0x1.fffffffffffedp-1'),
    ('0x1.0000000000000p+0', -13, '0x1.0000000000000p+0'),
    ('0x1.0000000000000p-2', -13, '0x1.0000000000000p+13'),
    ('0x1.999999999999ap-4', -13, '0x1.82052d48065bdp+21'),
    ('0x1.a25b0cc84ecb8p-38', -13, '0x1.506fb7c005471p+242'),
    ('0x1.304d04a0d29aap+12', -13, '0x1.4cf52f9d822d4p-80'),
    ('0x1.ffffffffffffap-1', -13, '0x1.0000000000014p+0'),
    ('0x1.0000000000000p-120', 15, '0x1.0000000000000p-900'),
    ('0x1.0000000000000p+2', 15, '0x1.0000000000000p+15'),
    ('0x1.2000000000000p+3', 15, '0x1.b5e4d60000000p+23'),
    ('0x1.f9f6e4990f227p+4', 15, '0x1.4b3af8545f235p+37'),
    ('0x1.62b3d6fbd6614p+106', 15, '0x1.7142863b74b32p+798'),
    ('0x1.64452addce064p+11', 15, '0x1.0de2f8e18451bp+86'),
    ('0x1.0000000000003p+0', 15, '0x1.0000000000017p+0'),
    ('0x1.0000000000000p+120', -15, '0x1.0000000000000p-900'),
    ('0x1.0000000000000p+1', -15, '0x1.6a09e667f3bcdp-8'),
    ('0x1.4000000000000p+3', -15, '0x1.0fa3389d6eb40p-25'),
    ('0x1.693aa550b031cp+68', -15, '0x1.35977bcc9b127p-514'),
    ('0x1.1c874077fb400p+13', -15, '0x1.47d37355f0c5cp-99'),
    ('0x1.ffffffffffffep-1', -15, '0x1.0000000000008p+0'),
    ('0x1.ffffffffffff2p-1', -15, '0x1.0000000000035p+0'),
    ('0x1.0000000000000p+0', 17, '0x1.0000000000000p+0'),
    ('0x1.0000000000000p-2', 17, '0x1.0000000000000p-17'),
    ('0x1.999999999999ap-4', 17, '0x1.b29ec0fbe4537p-29'),
    ('0x1.59989a9716306p-4', 17, '0x1.9a270f74e8f61p-31'),
    ('0x1.1387371b8879ep+12', 17, '0x1.de33bfea01ee3p+102'),
    ('0x1.fffffffffffffp-1', 17, '0x1.ffffffffffff8p-1'),
    ('0x1.0000000000000p-105', -17, '0x1.6a09e667f3bcdp+892'),
    ('0x1.0000000000000p+2', -17, '0x1.0000000000000p-17'),
    ('0x1.2000000000000p+3', -17, '0x1.0a10c2bec5da9p-27'),
    ('0x1.f9f6e4990f227p+4', -17, '0x1.906ed42284198p-43'),
    ('0x1.dfc03566842aep+7', -17, '0x1.bd0ac0edeeee8p-68'),
    ('0x1.9589991a78f08p+10', -17, '0x1.483e51ad28dd7p-91'),
    ('0x1.ffffffffffff6p-1', -17, '0x1.000000000002bp+0'),
]
for x, n, want in VECTORS:
    x, c, want = float.fromhex(x), n / 2, float.fromhex(want)
    assert x ** c == want, (x, c, x ** c, want)
    assert pow(x, c) == want, (x, c)
    assert x.__pow__(c) == want, (x, c)
    assert c.__rpow__(x) == want, (x, c)
    assert math.pow(x, c) == want, (x, c)
    if n == 1:
        assert math.sqrt(x) == want, x
    if x == int(x) and x < 2**53:
        assert int(x) ** c == want, (x, c)
# Constant exponents (the forms a compiler or a trace may specialise).
assert 2.0 ** 0.5 == float.fromhex('0x1.6a09e667f3bcdp+0'), "2.0 ** 0.5 == float.fromhex('0x1.6a09e667f3bcdp+0')"
assert 2.0 ** -0.5 == float.fromhex('0x1.6a09e667f3bcdp-1'), "2.0 ** -0.5 == float.fromhex('0x1.6a09e667f3bcdp-1')"
assert 2.0 ** 1.5 == float.fromhex('0x1.6a09e667f3bcdp+1'), "2.0 ** 1.5 == float.fromhex('0x1.6a09e667f3bcdp+1')"
assert 2.0 ** -1.5 == float.fromhex('0x1.6a09e667f3bcdp-2'), "2.0 ** -1.5 == float.fromhex('0x1.6a09e667f3bcdp-2')"
assert 9.0 ** 9.5 == 1162261467.0, "9.0 ** 9.5 == 1162261467.0"
assert 4 ** 0.5 == 2.0 and 4 ** -1.5 == 0.125 and True ** 0.5 == 1.0, "4 ** 0.5 == 2.0 and 4 ** -1.5 == 0.125 and True ** 0.5 == 1.0"
assert pow(4.0, 0.5, None) == 2.0, "pow(4.0, 0.5, None) == 2.0"
assert (0.5).__rpow__(9) == 3.0, "(0.5).__rpow__(9) == 3.0"
# float.__pow__'s special cases.
inf, nan = math.inf, math.nan
assert repr(0.0 ** 0.5) == '0.0' and repr((-0.0) ** 0.5) == '0.0', "repr(0.0 ** 0.5) == '0.0' and repr((-0.0) ** 0.5) == '0.0'"
assert inf ** 0.5 == inf and inf ** -1.5 == 0.0, "inf ** 0.5 == inf and inf ** -1.5 == 0.0"
assert (-inf) ** 0.5 == inf and (-inf) ** -0.5 == 0.0, "(-inf) ** 0.5 == inf and (-inf) ** -0.5 == 0.0"
assert math.isnan(nan ** 0.5) and 1.0 ** 8.5 == 1.0 and 2.0 ** 0.0 == 1.0, "math.isnan(nan ** 0.5) and 1.0 ** 8.5 == 1.0 and 2.0 ** 0.0 == 1.0"
assert abs((-8.0) ** 0.5 - (1.7319121124709868e-16+2.8284271247461903j)) < 1e-15, "abs((-8.0) ** 0.5 - (1.7319121124709868e-16+2.8284271247461903j)) < 1e-15"
assert repr(1e-300 ** 1.5) == '0.0' and repr(1e300 ** -1.5) == '0.0', "repr(1e-300 ** 1.5) == '0.0' and repr(1e300 ** -1.5) == '0.0'"
# Bases outside the half-integer range take the C library's pow (within an ulp of these).
close = lambda a, b: abs(a - b) <= 4e-16 * b
assert close(5e-324 ** 0.5, 2.2227587494850775e-162), "close(5e-324 ** 0.5, 2.2227587494850775e-162)"
assert close(1.7976931348623157e308 ** 0.5, 1.3407807929942597e+154), "close(1.7976931348623157e308 ** 0.5, 1.3407807929942597e+154)"
assert close(2.2250738585072014e-308 ** 0.5, 1.4916681462400413e-154), "close(2.2250738585072014e-308 ** 0.5, 1.4916681462400413e-154)"
assert close(2.2250738585072014e-308 ** -0.5, 6.703903964971299e+153), "close(2.2250738585072014e-308 ** -0.5, 6.703903964971299e+153)"
assert close(1.7976931348623157e308 ** -0.5, 7.458340731200207e-155), "close(1.7976931348623157e308 ** -0.5, 7.458340731200207e-155)"
def raises(kind, message, f):
    try:
        f()
    except kind as e:
        assert message is None or str(e) == message, str(e)
    else:
        raise AssertionError(kind)
raises(ZeroDivisionError, 'zero to a negative power', lambda: 0.0 ** -0.5)
raises(ZeroDivisionError, 'zero to a negative power', lambda: (-0.0) ** -1.5)
raises(OverflowError, None, lambda: 1e300 ** 1.5)
raises(OverflowError, None, lambda: 1e200 ** 2.5)
raises(ValueError, 'math domain error', lambda: math.pow(0.0, -1.5))
raises(ValueError, 'math domain error', lambda: math.pow(-8.0, 0.5))
raises(OverflowError, 'math range error', lambda: math.pow(1e300, 1.5))
raises(TypeError, 'pow() 3rd argument not allowed unless all arguments are integers', lambda: pow(4.0, 0.5, 3))
"#;
