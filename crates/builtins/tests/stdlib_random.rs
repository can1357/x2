//! CPython 3.15.2 `_random` vectors and unchanged `random.py` integration.
//!
//! By-design budget: nine Match-driver interpreter starts: eight non-stress instances
//! across the seven oracle/isolation tests, plus one native-only stress program with
//! at most twelve constructor/method invocations, including reentrant callbacks.
//! No driver matrix; facade imports, long vectors and repeated state tuples are non-stress.

mod support;

use abi::Value;
use objects::{Gc, dict, intern};
use vm::{Driver, VmThread, call, function};

enum GcMode {
    Normal,
    Stress,
}

fn interpreter(mode: GcMode) -> Box<vm::Interpreter> {
    let mut interp = support::start(support::config(
        Driver::Match,
        false,
        matches!(mode, GcMode::Stress),
    ));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    interp
}

fn run(vm: &mut VmThread, source: &str) -> Value {
    let unit = support::compile(vm, source, "<random test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<dict::Dict>::exact(globals).expect("dict");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("key");
    let name = intern::intern_static(&mut vm.rt, "__main__").expect("name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("module name");
    let function = function::new(vm, code, globals, vm.builtins()).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    globals
}

#[test]
fn native_generator_owners_and_reentrant_conversions_survive_gc_stress() {
    let mut interp = interpreter(GcMode::Stress);
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import _random
R = _random.Random
r = R(42)
class HashSeed:
    def __hash__(self):
        scratch = [r, r.getstate(), object()]
        return 42
r.seed(HashSeed())
class Bits:
    def __index__(self):
        scratch = [r, object()]
        r.seed(42)
        return 65
assert r.getrandbits(Bits()) == 2053695854357871005
saved = r.getstate()
assert len(saved) == 625
class StateIndex:
    def __index__(self):
        r.seed(7)
        scratch = [r, object()]
        return 624
r.setstate((0,) * 624 + (StateIndex(),))
assert r.random() == 0.0
r.seed(42)
method = r.random
del r
scratch = [method, object()]
assert method() == 0.6394267984578837
",
    );
}

#[test]
fn mt19937_complete_state_and_float_oracle_vectors() {
    let mut interp = interpreter(GcMode::Normal);
    let vm = interp.main_context_mut();
    assert!(vm.native_initializer("_random").is_some());
    run(
        vm,
        r"import _random
R = _random.Random
expected = (
2147483648, 3564348608, 1266698288, 4212342371, 3595291661, 3180588708, 3037210256, 946923017,
2565409715, 2900535780, 924383152, 4180157270, 4230508198, 2039675917, 3755350407, 2362848650,
2818100609, 2097423432, 524478045, 540883378, 281170210, 1485176884, 1493190386, 1773214509,
380915208, 3667698522, 2648371337, 2961234806, 3857480267, 1582950522, 246289694, 3322185604,
1944574775, 302623699, 169865066, 1143540808, 3733177770, 513116636, 1411153081, 3205493053,
768926902, 549624109, 1470655403, 59539609, 3678480009, 3087139671, 1176835859, 2078491503,
2299934332, 1592059249, 1062716176, 2654193596, 3531838733, 2661260596, 3881209635, 2106865768,
4154287292, 2082185616, 2301197011, 2177349827, 3082181756, 1787663536, 3714670796, 3018262113,
1670056238, 1856738750, 99824592, 2279837081, 1414647942, 3416675731, 3458782472, 3997022236,
468762002, 2666158583, 953353270, 1788980658, 3802061067, 407586584, 1844776834, 1906917274,
3154715663, 3028370222, 4156024188, 3996363428, 80495456, 2659800972, 2005649973, 3818358673,
3952623596, 2506862371, 3282302532, 263923435, 3384662671, 3292439172, 3119957588, 1224426111,
899864150, 215262826, 1619647231, 3347694949, 3497868538, 2029552053, 2992804824, 4080010250,
2023513186, 1885979437, 3564622190, 3775424270, 2297810139, 3549449169, 2664856277, 3274801974,
2794883969, 980412666, 2980215653, 2794389321, 2816521934, 1266970739, 542306338, 3646225311,
3598997630, 2111980720, 2949252482, 2489027658, 352815024, 11610683, 1386663624, 2004196796,
1161461546, 1921293780, 2463949525, 1647009713, 3550093655, 2563894064, 3486310554, 1506105865,
243092931, 2659437476, 4200687059, 2284345122, 1974438610, 3591096528, 967119212, 3362401375,
140678365, 311602112, 2361740275, 2139598582, 3632873481, 2762232439, 4156482318, 381637792,
3253346525, 2492118775, 1502434558, 3164497290, 3550998357, 2412448305, 2223955385, 4122879535,
350121793, 1835149778, 2175117867, 989674750, 3178241202, 3553093569, 3470650311, 2829698151,
3209427769, 1779174943, 275388428, 4044574515, 715447260, 3180940440, 4020772289, 1322708567,
3189868792, 4250485633, 716970023, 2307550151, 1074996711, 1217573599, 197006094, 2178394212,
1255233746, 4164251484, 1405608772, 2808160475, 1304736088, 1796071066, 2761748078, 3570739698,
1616118556, 2232868135, 3567541936, 3470600401, 3031621994, 3351764214, 1359785149, 2617497797,
3340028190, 356162828, 2083806068, 2503635608, 4024838996, 2577080371, 2897993505, 3120733934,
905794891, 2506078507, 4211618666, 3777871979, 809751414, 4080874167, 1562977008, 3917373055,
2132779194, 4014249473, 4067327082, 2582869847, 1780081876, 1842619106, 3381761227, 921004274,
1393256920, 1883566732, 2702071861, 865327389, 1622085203, 3021825820, 2687061406, 1748902923,
689023977, 308399650, 2377287978, 1646969411, 1051806316, 4277884230, 2041056290, 101134519,
2032472116, 4112521069, 151202901, 2773743461, 551348559, 3476836808, 510935951, 625057077,
3757450756, 2977698135, 3027776859, 2616998041, 2773430005, 544190486, 2241368212, 1141105829,
1452816309, 4199229235, 3218013033, 4229475816, 1659576351, 3020348754, 1193400518, 3208584597,
1151197733, 2597187966, 503065140, 2421841572, 1437291709, 1909275895, 2872630545, 793588217,
3792934707, 1784451785, 2921385648, 1669902526, 4189978976, 1196986251, 434805516, 1907541826,
2624415034, 1687778718, 650746582, 1949153382, 4148493093, 841300520, 1164202054, 4203468658,
4106300911, 850346789, 1715730760, 3114661489, 2866524548, 1360448945, 3601318775, 1743078223,
2413855408, 1211895622, 325117146, 2721152875, 1284334485, 2446538832, 739014618, 2237045115,
842553465, 2538598293, 746460793, 4010387366, 2002655192, 4193733112, 1194380773, 3918217378,
1447487475, 5659228, 3408847694, 4190318700, 1862549564, 781683719, 1194618118, 755053413,
3436011942, 2885435303, 3081151348, 2017642831, 1053816502, 1086627485, 2157296554, 110650022,
965352898, 1003174194, 1288956241, 4057404871, 2965068465, 2897064481, 2457377317, 1879872545,
358455290, 375086701, 3015902095, 1676249984, 924455526, 2084169389, 1989014644, 1993749926,
2009424973, 2113340508, 3980883273, 2915977458, 203328382, 3020815229, 2415050113, 4103009585,
3700885489, 2916647550, 1523006503, 174302338, 2476909338, 1969322490, 4285741984, 1528449097,
3355315515, 4217241278, 599579127, 2572243673, 3035856735, 1539140489, 1782314913, 4238644287,
1746424142, 1978148312, 2380746849, 184941882, 1106717981, 1720750349, 981701307, 3953154731,
3257809181, 2892339376, 3339778166, 3676936849, 87425948, 3029257381, 2037942523, 3807628706,
2861474706, 1058852346, 1322765211, 2686046342, 2689342655, 2303436168, 2571627181, 1986057734,
1183564308, 2829677523, 1295563975, 503126586, 2025890348, 4179277821, 1735262467, 981331774,
1613447066, 1011606109, 2000062246, 3581448390, 3477731384, 3641307373, 3508544379, 2327233491,
3931944343, 4189052882, 2990416380, 422406169, 202291313, 2531006461, 4277024116, 3815144003,
821314585, 1344175168, 3562834071, 1339615445, 1831545190, 3115548822, 743512780, 4006999448,
3720181735, 1012033521, 919931041, 2628967879, 1151876565, 1268107129, 3674829936, 834977846,
743987006, 3947536548, 3706529695, 4121073678, 2507605742, 1595636918, 2708047833, 2427507331,
3868216331, 3254240010, 2097683411, 3279710596, 3686819053, 1843541720, 1683793619, 3245287285,
3571828776, 3733296431, 3806747478, 1390930605, 3860422228, 114397037, 1931519825, 2770684378,
1556101783, 1436111731, 4031950081, 562876656, 1775895782, 612364620, 1313509772, 4283410242,
3252958463, 2176555836, 3933073367, 3013277102, 1444071961, 3120949516, 2824578890, 325676929,
943677134, 1800649256, 1721927060, 347498719, 1435221321, 2623572981, 1408548470, 4145586315,
2901889237, 1849377952, 1239144551, 3382598266, 2992893897, 3738297588, 611280106, 3897415338,
2370299241, 1772308583, 3697465753, 354508058, 2702360134, 591308331, 3524072501, 976616000,
2563717192, 3078266097, 1376594703, 4209795919, 2454412767, 2712206031, 2963860163, 3734324882,
2248653800, 324872786, 3789837448, 3779000146, 527733939, 2844165793, 576499681, 1618787435,
2638888650, 57511068, 2804627518, 2993670030, 481402236, 2810124845, 1416045214, 1723694191,
1214944572, 3188123783, 1139185907, 3851015362, 1719652470, 1661343029, 3644307578, 3564178709,
1256656955, 46631590, 4231317929, 3098958589, 1834956625, 2206185428, 3695688374, 3647957317,
1064098871, 1739100906, 2579568980, 27974051, 2617466775, 964075233, 907049942, 4164146575,
3377168066, 2524828266, 1083546008, 2992960953, 2260789066, 1543742095, 2843842831, 1375722284,
3574521313, 110842534, 2310998251, 3076511734, 783145600, 1287776608, 3087144146, 305559823,
2356293719, 3228441476, 1678938122, 3775814061, 1620283952, 2512027726, 1031432407, 962295099,
3877418501, 968669928, 304126693, 3711291137, 3847527101, 494066767, 4050229756, 4169448589,
671763915, 1095747781, 4006132710, 394725957, 200521654, 2715998750, 1477567673, 895171901,
3370105999, 2684157455, 4153990023, 3966076501, 2043374409, 144443759, 6764556, 1611650045,
1480956755, 1388276468, 4136518438, 1538041336, 266773992, 1623357516, 2267298390, 3183919402,
1084292424, 2796136160, 2413448816, 2850375199, 3510894040, 2644778623, 3317288284, 3697317540,
1465776787, 1843489446, 1416711171, 744701117, 1286781349, 3748640476, 861982119, 2377742909,
1171768136, 2701877439, 3839724288, 2869791015, 2386067954, 2629214347, 955801623, 3831079317,
624,
)
r = R(42)
assert type(r.getstate()) is tuple and r.getstate() == expected
assert R(-42).getstate() == expected
assert [r.random() for _ in range(5)] == [0.6394267984578837, 0.025010755222666936, 0.27502931836911926, 0.22321073814882275, 0.7364712141640124]
assert r.getstate()[-1] == 10
assert r.setstate(expected) is None
assert r.random() == 0.6394267984578837
for seed, values in [
    (0, [0.8444218515250481, 0.7579544029403025, 0.420571580830845, 0.25891675029296335, 0.5112747213686085]),
    (1, [0.13436424411240122, 0.8474337369372327, 0.763774618976614, 0.2550690257394217, 0.49543508709194095]),
    (2**32, [0.11299430095636409, 0.41782886486292836, 0.0166763664992291, 0.6117214625782752, 0.8056470212514185]),
    (2**64 + 123, [0.7432318140414349, 0.9126915163433719, 0.03128271559721574, 0.5389156997133313, 0.7153615983194801]),
    (2**200 + 2**99 + 12345, [0.571777993436784, 0.24795956784529105, 0.4961087010469203, 0.25702245380052513, 0.4698633489954791]),
    (2**25000 + 2**19937 + 2**100 + 17, [0.8179225626684178, 0.007944164497979633, 0.5588820159284517, 0.6941753687854457, 0.9607325470311727]),
]:
    for signed in [seed, -seed]:
        r = R(signed)
        assert [r.random() for _ in values] == values
assert R(True).getstate() == R(1).getstate()
assert R(False).getstate() == R(0).getstate()
r = R.__new__(R, 1, 2, ignored=3)
assert r.getstate() == (0,)*625
assert r.random() == 0.0 and r.getstate()[-1] == 2
r.setstate((0,)*624 + (624,))
assert r.random() == 0.0 and r.getstate()[-1] == 2
",
    );
}

#[test]
fn exact_getrandbits_word_order_truncation_and_twist_boundaries() {
    let mut interp = interpreter(GcMode::Normal);
    let vm = interp.main_context_mut();
    run(
        vm,
        r"from _random import Random as R
r = R(42)
for bits, expected in [
    (0, 0), (1, 1), (2, 0), (7, 3), (8, 189), (31, 590620971),
    (32, 1051802512), (33, 958682846), (63, 945351111358374057),
    (64, 13662908291426823533), (65, 10060236952204337488),
    (100, 2518083635803577543239042153),
    (127, 85981746675021656560511099373161834842),
    (128, 67660945350846038872867170685615466052),
    (129, 185433977588038429421599058870231961521),
    (1024, 82590494780563761065010487440403403704779539200609571945460044929254041883169339183507494505151120610232877585001661145124208421482459499245856939713367689428434332577761900296230376672397676015992927422862079981880825104498373947585511553851295692626469381160751668191212965301234777343967997186293992704992),
]:
    assert r.getrandbits(bits) == expected
assert r.getstate()[-1] == 64
r.seed(42)
for _ in range(620):
    r.getrandbits(32)
assert [r.getrandbits(32) for _ in range(12)] == [3860851904, 1536778950, 902271852, 2929454134, 1071722055, 2864457210, 441495235, 1519038154, 3350573756, 2404681399, 3797329628, 3756862531]
assert r.getstate()[-1] == 8
for bits in [0, 1, 31, 32, 33, 63, 64, 65, 623*32, 624*32, 625*32, 2**16+1]:
    r.seed(42)
    saved = r.getstate()
    value = r.getrandbits(bits)
    assert 0 <= value < 2**bits or bits == 0 and value == 0
    after = r.getstate()
    r.setstate(saved)
    assert r.getrandbits(bits) == value and r.getstate() == after
r.seed(42)
saved = r.getstate()
assert r.getrandbits(0) == 0 and r.getstate() == saved
assert r.random() == 0.6394267984578837
",
    );
}

#[test]
fn native_hash_seeds_integer_subclasses_and_reentrant_gc_callbacks() {
    let mut interp = interpreter(GcMode::Normal);
    let vm = interp.main_context_mut();
    run(
        vm,
        r"import _random, gc
R = _random.Random
class Integer(int):
    def __abs__(self):
        raise AssertionError('must read stored int')
    def __int__(self):
        raise AssertionError('must read stored int')
    def __index__(self):
        raise AssertionError('must read stored int')
    def __hash__(self):
        raise AssertionError('must read stored int')
for value in [-42, 0, 2**200 + 12345, -(2**200 + 12345)]:
    assert R(Integer(value)).getstate() == R(value).getstate()
for value in [0., -0., 1., -1., 1.5, -1.5, float('inf'), float('-inf'), (), (1, 2, 3), 'abc', b'abc', object()]:
    assert R(value).getstate() == R(hash(value) % 2**64).getstate()
assert [R(1.5).random(), R(-1.5).random()] == [0.551763726942059, 0.7101153317194698]
class Hashable:
    def __hash__(self):
        gc.collect()
        return -3
assert R(Hashable()).getstate() == R(2**64 - 3).getstate()
r = R(42)
class ReentrantHash:
    def __hash__(self):
        r.seed(7)
        r.random()
        gc.collect()
        return 42
assert r.seed(ReentrantHash()) is None
assert r.getstate() == R(42).getstate()
class FailingHash:
    def __hash__(self):
        r.seed(7)
        gc.collect()
        raise RuntimeError('hash failed')
try:
    r.seed(FailingHash())
except RuntimeError as error:
    assert str(error) == 'hash failed'
else:
    raise AssertionError('hash error swallowed')
assert r.getstate() == R(7).getstate()
class Index:
    def __index__(self):
        r.seed(42)
        gc.collect()
        return 65
r.seed(1)
assert r.getrandbits(Index()) == R(42).getrandbits(65)
class StateIndex:
    def __index__(self):
        r.seed(7)
        gc.collect()
        return 624
r.setstate((0,)*624 + (StateIndex(),))
assert r.getstate() == (0,)*624 + (624,)
class FailingIndex:
    def __index__(self):
        r.seed(7)
        gc.collect()
        raise RuntimeError('index failed')
try:
    r.setstate((0,)*624 + (FailingIndex(),))
except RuntimeError as error:
    assert str(error) == 'index failed'
else:
    raise AssertionError('index error swallowed')
assert r.getstate() == R(7).getstate()
class Tuple(tuple):
    def __len__(self):
        raise AssertionError('tuple storage required')
    def __getitem__(self, key):
        raise AssertionError('tuple storage required')
r.setstate(Tuple((0,)*624 + (624,)))
assert r.random() == 0.0
state = list(R(42).getstate())
state[0] = Integer(2**32 + 7)
state[-1] = Integer(3)
r.setstate(tuple(state))
assert r.getstate()[0] == 7 and r.getstate()[-1] == 3
state[0] = 2**64 - 1
r.setstate(tuple(state))
assert r.getstate()[0] == 2**32 - 1
r.seed()
assert len(r.getstate()) == 625 and r.getstate()[0] == 2**31 and r.getstate()[-1] == 624
r.seed(None)
assert 0 <= r.random() < 1
assert r.getstate()[-1] == 2
# Bound native methods and subclass slots keep their owner alive across collections.
class Child(R):
    __slots__ = ('payload',)
r = Child(42)
r.payload = [r]
f = r.random
del r
gc.collect()
assert f() == 0.6394267984578837
",
    );
}

#[test]
fn native_exact_errors_and_constructor_subclass_rules() {
    let mut interp = interpreter(GcMode::Normal);
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"import _random
R = _random.Random
r = R(42)
class Index:
    def __index__(self):
        return 7
class BadIndex:
    def __index__(self):
        return 1.5
cases = [
(R, (), {'seed': 1}, TypeError, 'Random() takes no keyword arguments'),
(R, (1, 2), {}, TypeError, 'Random expected at most 1 argument, got 2'),
(r.__init__, (1, 2), {}, TypeError, 'Random expected at most 1 argument, got 2'),
(r.__init__, (), {'seed': 1}, TypeError, 'Random() takes no keyword arguments'),
(r.seed, (1, 2), {}, TypeError, 'seed expected at most 1 argument, got 2'),
(r.seed, (), {'n': 1}, TypeError, 'Random.seed() takes no keyword arguments'),
(r.random, (1,), {}, TypeError, 'Random.random() takes no arguments (1 given)'),
(r.getstate, (1,), {}, TypeError, 'Random.getstate() takes no arguments (1 given)'),
(r.getrandbits, (), {}, TypeError, 'Random.getrandbits() takes exactly one argument (0 given)'),
(r.getrandbits, (1, 2), {}, TypeError, 'Random.getrandbits() takes exactly one argument (2 given)'),
(r.getrandbits, (), {'k': 1}, TypeError, 'Random.getrandbits() takes no keyword arguments'),
(r.setstate, (), {}, TypeError, 'Random.setstate() takes exactly one argument (0 given)'),
(r.getrandbits, (-1,), {}, ValueError, 'Cannot convert negative int'),
(r.getrandbits, (-2**100,), {}, ValueError, 'Cannot convert negative int'),
(r.getrandbits, (2**64,), {}, OverflowError, 'Python int too large for C uint64_t'),
(r.getrandbits, (1.5,), {}, TypeError, "'float' object cannot be interpreted as an integer"),
(r.getrandbits, (None,), {}, TypeError, "'NoneType' object cannot be interpreted as an integer"),
(r.getrandbits, (BadIndex(),), {}, TypeError, 'BadIndex.__index__() must return an int, not float'),
(r.seed, ([],), {}, TypeError, "unhashable type: 'list'"),
(r.seed, (bytearray(b'abc'),), {}, TypeError, "unhashable type: 'bytearray'"),
(r.setstate, ([],), {}, TypeError, 'state vector must be a tuple'),
(r.setstate, ((),), {}, ValueError, 'state vector is the wrong size'),
(r.setstate, ((0,)*624,), {}, ValueError, 'state vector is the wrong size'),
(r.setstate, ((0,)*626,), {}, ValueError, 'state vector is the wrong size'),
(r.setstate, ((-1,)+(0,)*624,), {}, OverflowError, "can't convert negative value to unsigned int"),
(r.setstate, ((2**64,)+(0,)*624,), {}, OverflowError, 'Python int too large to convert to C unsigned long'),
(r.setstate, ((1.0,)+(0,)*624,), {}, TypeError, 'an integer is required'),
(r.setstate, ((Index(),)+(0,)*624,), {}, TypeError, 'an integer is required'),
(r.setstate, ((0,)*624+(-1,),), {}, ValueError, 'invalid state'),
(r.setstate, ((0,)*624+(625,),), {}, ValueError, 'invalid state'),
(r.setstate, ((0,)*624+(2**63,),), {}, OverflowError, 'Python int too large to convert to C long'),
(r.setstate, ((0,)*624+(-2**63-1,),), {}, OverflowError, 'Python int too large to convert to C long'),
(r.setstate, ((0,)*624+(1.0,),), {}, TypeError, "'float' object cannot be interpreted as an integer"),
(R.__new__, (object,), {}, TypeError, '_random.Random.__new__(object): object is not a subtype of _random.Random'),
(R.seed, (1,), {}, TypeError, "descriptor 'seed' for '_random.Random' objects doesn't apply to a 'int' object"),
]
for function, arguments, keywords, kind, message in cases:
    saved = r.getstate()
    try:
        function(*arguments, **keywords)
    except kind as error:
        assert str(error) == message, (str(error), message)
    else:
        raise AssertionError((function, arguments))
    assert r.getstate() == saved
for bits in [2**63, 2**64-1]:
    saved = r.getstate()
    try:
        r.getrandbits(bits)
    except MemoryError as error:
        assert str(error) == ''
    else:
        raise AssertionError('unallocatable bit request')
    assert r.getstate() == saved
class Child(R):
    pass
try:
    Child(seed=1)
except TypeError as error:
    assert str(error) == 'Random() takes no keyword arguments'
else:
    raise AssertionError('inherited __new__ must reject keywords')
class CustomNew(R):
    def __new__(cls, *args, **kwargs):
        return super().__new__(cls)
r = CustomNew(42, ignored=1)
assert r.random() == 0.6394267984578837
r.__init__(42, ignored=2)
assert r.random() == 0.6394267984578837
class CustomInit(R):
    def __init__(self, *, value):
        self.seed(value)
assert CustomInit(value=42).random() == 0.6394267984578837
class SkipInit(R):
    def __init__(self):
        pass
assert SkipInit().getstate() == (0,)*625
try:
    R.custom_attribute = 42
except TypeError as error:
    assert str(error) == "cannot set 'custom_attribute' attribute of immutable type '_random.Random'", str(error)
else:
    raise AssertionError('_random.Random is immutable')
try:
    R(1).custom_attribute = 42
except AttributeError:
    pass
else:
    raise AssertionError('native base has no instance dict')
"#,
    );
}

#[test]
fn unchanged_python_random_facade_uses_the_native_core() {
    let mut interp = interpreter(GcMode::Normal);
    let vm = interp.main_context_mut();
    run(
        vm,
        r"import random, _random
assert random.Random.__base__ is _random.Random
r = random.Random(42)
assert [r.random() for _ in range(5)] == [0.6394267984578837, 0.025010755222666936, 0.27502931836911926, 0.22321073814882275, 0.7364712141640124]
for seed in ['abc', b'abc', bytearray(b'abc')]:
    r = random.Random(seed)
    assert [r.random() for _ in range(3)] == [0.7720246314157545, 0.5581691373899791, 0.7095325359498886]
for seed in ['abc', b'abc']:
    r = random.Random()
    r.seed(seed, version=1)
    other = random.Random()
    other.seed(seed, version=1)
    assert r.getstate() == other.getstate()
r = random.Random(42)
assert [r.randrange(10**30) for _ in range(3)] == [873491343714207852616756591005, 176140902141063639299770569303, 925123444424254823561077285033]
assert r.randbytes(17) == b'P\xe1e\xe44$\x9d\x8b\x82\x9fA\x16i\x84*\x97l'
items = list(range(10))
r.shuffle(items)
assert items == [5, 3, 2, 8, 4, 6, 7, 1, 9, 0]
assert r.sample(range(100), 5) == [91, 83, 89, 69, 53]
assert r.choices('abcd', [1, 2, 3, 4], k=5) == ['b', 'c', 'd', 'a', 'd']
assert r.gauss() == -0.2919520493500683
saved = r.getstate()
assert r.gauss() == -0.8640336647824881
r.setstate(saved)
assert r.gauss() == -0.8640336647824881
assert r.binomialvariate(100, .25) == 23
assert r.getstate()[1][-1] == 54
version, state, cached = random.Random(42).getstate()
r.setstate((2, tuple(x - 2**32 if x >= 2**31 else x for x in state), cached))
assert r.random() == 0.6394267984578837
random.seed(42)
assert random.random() == 0.6394267984578837
class Hashable:
    def __hash__(self):
        return 42
assert _random.Random(Hashable()).random() == 0.6394267984578837
try:
    random.Random(Hashable())
except TypeError as error:
    assert str(error) == 'The only supported seed types are:\nNone, int, float, str, bytes, and bytearray.'
else:
    raise AssertionError('Python facade must retain stricter seed types')
class OnlyRandom(random.Random):
    def random(self):
        return 0.5
class OnlyBits(random.Random):
    def getrandbits(self, bits):
        return 0
assert OnlyRandom._randbelow is random.Random._randbelow_without_getrandbits
assert OnlyBits._randbelow is random.Random._randbelow_with_getrandbits
assert OnlyBits(42).randrange(100) == 0
",
    );
}

#[test]
fn reimport_keeps_existing_generators_and_defining_base_rules_alive() {
    let mut interp = interpreter(GcMode::Normal);
    let vm = interp.main_context_mut();
    run(
        vm,
        r"import _random, sys, gc
old = _random.Random
r = old(42)
del sys.modules['_random']
import _random
# Native types are shared per interpreter across module reimports by project policy.
assert _random.Random is old
assert r.random() == 0.6394267984578837
gc.collect()
try:
    r.__init__(seed=1)
except TypeError as error:
    assert str(error) == 'Random() takes no keyword arguments'
else:
    raise AssertionError('old defining base must survive a new module')
class Child(old):
    def __new__(cls, *args, **kwargs):
        return super().__new__(cls)
assert Child(42, ignored=True).random() == 0.6394267984578837
assert _random.Random(42).random() == 0.6394267984578837
",
    );
}

#[test]
fn module_and_type_state_are_interpreter_local() {
    let mut interp = interpreter(GcMode::Normal);
    let first = interp.main_context_mut();
    run(
        first,
        r"import _random
_random.probe = _random.Random(42)
try:
    _random.Random.probe = 1
except TypeError as error:
    assert str(error) == 'cannot set {!r} attribute of immutable type {!r}'.format('probe', '_random.Random'), str(error)
else:
    raise AssertionError('_random.Random is immutable')
",
    );
    support::deep(|| {
        let mut interp = interpreter(GcMode::Normal);
        run(
            interp.main_context_mut(),
            r"import _random
assert not hasattr(_random, 'probe')
_random.probe = _random.Random(7)
_random.probe.random()
",
        );
    });
    run(
        first,
        r"import _random
assert _random.probe.random() == 0.6394267984578837
assert not hasattr(_random.Random, 'probe')
",
    );
}
