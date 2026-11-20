//! Quickened subscript stores, string indexing, polymorphic method sites, unchecked field
//! forms, slice fusion and the inline float floor division and modulo, compiled from source.
//! Expected values were recorded with CPython 3.14.6.
mod support;

use abi::{Op, Value};
use objects::dict::{self, Dict};
use objects::{BuiltinType, Gc, MethodDef, NativeFn, intern, string};
use support::{MODES, config, describe_pending, repr_of};
use vm::function::{self, Function};
use vm::quicken::SiteKind;
use vm::{Quicken, VmThread, call, source};

const QUICKEN: [Quicken; 3] = [Quicken::On, Quicken::Off, Quicken::DeoptStress];

static BUILD_CLASS: MethodDef =
    MethodDef::method("__build_class__", NativeFn::Keywords(build_class_builtin));

fn build_class_builtin(
    rt: &mut objects::Rt,
    _this: Value,
    args: &[Value],
    names: Value,
) -> objects::PyResult<Value> {
    // SAFETY: the callback is installed only in a VM runtime.
    vm::class::build_class(unsafe { VmThread::from_rt(rt) }, args, names)
}

/// An interpreter with class support and the builtins the programs below use.
fn interpreter(driver: vm::Driver, reenter: bool, mode: Quicken) -> support::TestVm {
    let mut settings = config(driver, reenter, false);
    settings.quicken = mode;
    settings.cache_stats = true;
    let mut vm = support::start_vm(settings);
    vm::modules::install(&mut vm).expect("module attributes");
    vm::callables::install(&mut vm).expect("callable attributes");
    vm::class::install(&mut vm).expect("class support");
    let builtins = dict::new(&mut vm.rt).expect("builtins");
    vm.set_builtins(builtins);
    let builtins = Gc::<Dict>::downcast(builtins).expect("dict");
    for (name, builtin) in [
        ("object", BuiltinType::Object),
        ("type", BuiltinType::Type),
        ("list", BuiltinType::List),
        ("dict", BuiltinType::Dict),
        ("tuple", BuiltinType::Tuple),
        ("range", BuiltinType::Range),
        ("str", BuiltinType::Str),
        ("IndexError", BuiltinType::IndexError),
        ("KeyError", BuiltinType::KeyError),
        ("TypeError", BuiltinType::TypeError),
    ] {
        let key = string::from_str(&mut vm.rt, name).expect("name");
        let value = vm.rt.ty(builtin).value(&vm.rt);
        dict::setitem(&mut vm.rt, builtins, key, value).expect("builtin");
    }
    let build_class = objects::descr::new_native_function(&mut vm.rt, &BUILD_CLASS, Value::NONE)
        .expect("build_class");
    let key = intern::intern_static(&mut vm.rt, "__build_class__").expect("name");
    dict::setitem(&mut vm.rt, builtins, key, build_class).expect("build_class binding");
    vm
}

/// A fresh module namespace.
fn namespace(vm: &mut VmThread) -> Value {
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::downcast(globals).expect("dict");
    let key = vm.rt.name(objects::Name::DunderName);
    let name = intern::intern_static(&mut vm.rt, "core_caches").expect("module name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("module name binding");
    let key = vm.rt.name(objects::Name::Builtins);
    let builtins = vm.builtins();
    dict::setitem(&mut vm.rt, namespace, key, builtins).expect("module builtins");
    globals
}

/// Runs `source` as module code in `globals`.
fn run(vm: &mut VmThread, globals: Value, source: &str) -> Result<(), String> {
    let unit = source::compile(
        vm,
        source.as_bytes(),
        "<core>",
        &compiler::Options::default(),
    )
    .map_err(|_| describe_pending(vm))?;
    let code = vm.load_code(&unit).expect("code");
    let builtins = vm.builtins();
    let function = function::new(vm, code, globals, builtins).expect("function");
    call::run_with_locals(vm, function, globals).map_err(|_| describe_pending(vm))?;
    Ok(())
}

fn binding(vm: &mut VmThread, globals: Value, name: &str) -> Value {
    let key = string::from_str(&mut vm.rt, name).expect("key");
    dict::getitem(
        &mut vm.rt,
        Gc::<Dict>::downcast(globals).expect("dict"),
        key,
    )
    .unwrap_or_else(|_| panic!("binding {name}: {}", describe_pending(vm)))
}

fn shown(vm: &mut VmThread, globals: Value, name: &str) -> String {
    let value = binding(vm, globals, name);
    repr_of(vm, value)
}

/// Whether the function bound to `name` has a `canonical` instruction now running as `form`.
fn has_form(vm: &mut VmThread, globals: Value, name: &str, canonical: Op, form: Op) -> bool {
    let function = Gc::<Function>::exact(binding(vm, globals, name)).expect("function");
    let code = function.code();
    (0..code.canon().len()).any(|pc| {
        // SAFETY: `pc` is below the length of the code's execution copy, which has the
        // canonical copy's length.
        let running = unsafe { (*code.at(pc as u32)).op() };
        code.canon()[pc].op() == Some(canonical) && running == Some(form)
    })
}

/// Whether this configuration installs quickened forms and runs them.
fn quickens(vm: &VmThread) -> bool {
    vm.config().quicken == Quicken::On && !vm.config().step_reenter
}

const STORES: &str = "\
def fill(a, n):
    for i in range(n):
        a[i] = i * 2
        a[-1] = i
        a[0] = -i
    return a
for _ in range(64):
    r = fill([0] * 8, 8)
s = 'abc\\xe9\\u20acz'
def chars(s):
    out = []
    for i in range(-6, 6):
        out.append(s[i])
    return out
for _ in range(64):
    c = chars(s)
class L(list):
    __slots__ = ('tag',)
def tagged(x, n):
    for i in range(n):
        x.tag = i
        x[0] = x.tag
    return x
for _ in range(64):
    t = tagged(L([0, 1]), 5)
tag = t.tag
class P:
    __slots__ = ('x', 'y')
def bump(p, n):
    for i in range(n):
        p.x = p.x + i
        p.y = p.x
    return (p.x, p.y)
for _ in range(64):
    p = P()
    p.x = 1
    q = bump(p, 10)
def flip(w):
    flips = 0
    while w[0]:
        k = w[0] + 1
        w[:k] = w[:k][::-1]
        flips += 1
    return (flips, w)
for _ in range(64):
    f = flip([3, 1, 4, 0, 2])
";

#[test]
fn list_and_string_subscripts_slot_fields_and_slice_fusion_in_every_mode() {
    for (driver, reenter) in MODES {
        for mode in QUICKEN {
            let mut vm = interpreter(driver, reenter, mode);
            let globals = namespace(&mut vm);
            run(&mut vm, globals, STORES).expect("program");
            assert_eq!(shown(&mut vm, globals, "r"), "[-7, 2, 4, 6, 8, 10, 12, 7]");
            assert_eq!(
                shown(&mut vm, globals, "c"),
                "['a', 'b', 'c', 'é', '€', 'z', 'a', 'b', 'c', 'é', '€', 'z']"
            );
            assert_eq!(shown(&mut vm, globals, "t"), "[4, 1]");
            assert_eq!(shown(&mut vm, globals, "tag"), "4");
            assert_eq!(shown(&mut vm, globals, "q"), "(46, 46)");
            assert_eq!(shown(&mut vm, globals, "f"), "(1, [0, 4, 1, 3, 2])");
            if quickens(&vm) {
                assert!(has_form(
                    &mut vm,
                    globals,
                    "fill",
                    Op::SET_ITEM,
                    Op::SET_ITEM_LIST_INT
                ));
                assert!(has_form(
                    &mut vm,
                    globals,
                    "chars",
                    Op::GET_ITEM,
                    Op::GET_ITEM_STR_INT
                ));
                assert!(has_form(
                    &mut vm,
                    globals,
                    "bump",
                    Op::LOAD_ATTR,
                    Op::LOAD_ATTR_SLOT
                ));
                assert!(has_form(
                    &mut vm,
                    globals,
                    "bump",
                    Op::STORE_ATTR,
                    Op::STORE_ATTR_SLOT
                ));
                assert!(has_form(
                    &mut vm,
                    globals,
                    "tagged",
                    Op::LOAD_ATTR,
                    Op::LOAD_ATTR_SLOT
                ));
            }
            if mode == Quicken::Off {
                assert!(!has_form(
                    &mut vm,
                    globals,
                    "fill",
                    Op::SET_ITEM,
                    Op::SET_ITEM_LIST_INT
                ));
            }
        }
    }
}

#[test]
fn store_and_index_errors_match_cpython() {
    for mode in QUICKEN {
        let mut vm = interpreter(vm::Driver::Threaded, false, mode);
        let globals = namespace(&mut vm);
        run(
            &mut vm,
            globals,
            "def put(a, i, v):\n    a[i] = v\ndef get(s, i):\n    return s[i]\nfor i in range(64):\n    put([0, 0, 0, 0], i % 4, i)\n    get('abcd', i % 4)\n",
        )
        .expect("warm-up");
        for (source, expected) in [
            (
                "put([0, 0, 0, 0], 4, 1)",
                "IndexError: list assignment index out of range",
            ),
            (
                "put([0, 0, 0, 0], -5, 1)",
                "IndexError: list assignment index out of range",
            ),
            ("get('abcd', 4)", "IndexError: string index out of range"),
            ("get('abcd', -5)", "IndexError: string index out of range"),
            (
                "put({}, [], 1)",
                "TypeError: cannot use 'list' as a dict key (unhashable type: 'list')",
            ),
        ] {
            assert_eq!(
                run(&mut vm, globals, source),
                Err(expected.to_owned()),
                "{source}"
            );
        }
        run(
            &mut vm,
            globals,
            "a = [0, 0]\nput(a, True, 7)\nb = get('xy\\u20ac', -1)\n",
        )
        .expect("bool index and a wide character");
        assert_eq!(shown(&mut vm, globals, "a"), "[0, 7]");
        assert_eq!(shown(&mut vm, globals, "b"), "'€'");
    }
}

#[test]
fn dict_stores_quicken_and_fall_back_for_keys_that_need_python() {
    for (driver, reenter) in MODES {
        for mode in QUICKEN {
            let mut vm = interpreter(driver, reenter, mode);
            let globals = namespace(&mut vm);
            run(
                &mut vm,
                globals,
                "class K:\n    def __hash__(self): return 1\n    def __eq__(self, o): return o == 1\ndef put(d, k, v):\n    d[k] = v\ndef store(d, keys, n):\n    for i in range(n):\n        for k in keys:\n            put(d, k, i)\n    return d\nd = store({}, ['a', 'b', 1, 2.5, 'a', True], 64)\ne = {K(): 'a'}\nput(e, 1, 'b')\nvalues = [v for v in e.values()]\n",
            )
            .expect("program");
            assert_eq!(
                shown(&mut vm, globals, "d"),
                "{'a': 63, 'b': 63, 1: 63, 2.5: 63}"
            );
            assert_eq!(shown(&mut vm, globals, "values"), "['b']");
            if quickens(&vm) {
                assert!(has_form(
                    &mut vm,
                    globals,
                    "put",
                    Op::SET_ITEM,
                    Op::SET_ITEM_DICT
                ));
            }
        }
    }
}

const METHODS: &str = "\
class Base:
    def m(self): return 0
class A(Base):
    def m(self): return 1
class B(Base):
    def m(self): return 2
class C(Base):
    def m(self): return 3
class D(Base): pass
class E(Base):
    def m(self): return 5
def total(objs, n):
    t = 0
    for _ in range(n):
        for o in objs:
            t += o.m()
    return t
r1 = total([A(), B(), C(), D()], 200)
";

#[test]
fn polymorphic_method_sites_cover_four_types_and_respect_shadowing() {
    for (driver, reenter) in MODES {
        for mode in QUICKEN {
            let mut vm = interpreter(driver, reenter, mode);
            let globals = namespace(&mut vm);
            run(&mut vm, globals, METHODS).expect("program");
            assert_eq!(shown(&mut vm, globals, "r1"), "1200");
            if quickens(&vm) {
                assert!(has_form(
                    &mut vm,
                    globals,
                    "total",
                    Op::LOAD_METHOD,
                    Op::LOAD_METHOD_POLY
                ));
                let attr = vm.cache_stats().expect("stats").kinds[SiteKind::Attr as usize];
                assert_eq!(attr.disabled, 0, "{attr:?}");
            }
            run(
                &mut vm,
                globals,
                "x = A()\nx.m = lambda: 100\nr2 = total([x, B(), C(), D()], 50)\nr3 = total([E(), A(), B(), C(), D()], 50)\n",
            )
            .expect("shadowing and a fifth type");
            assert_eq!(shown(&mut vm, globals, "r2"), "5250");
            assert_eq!(shown(&mut vm, globals, "r3"), "550");
        }
    }
}

const FLOATS: &str = "\
    [(3.0, 1.5), (-4.0, -0.5), (15.0, 0.0), (-30.0, -0.0), (0.0, 7.5), (-1.0, -inf), \
    (2.0, 1.5), (-3.0, -1.5), (-4.0, 0.5), (3.0, -1.5), (-15.0, 0.0), (30.0, -0.0), \
    (-1.0, inf), (0.0, -7.5), (-3.0, 1.5), (2.0, -1.5), (0.0, 0.0), (-0.0, -0.0), \
    (0.0, 0.0), (-0.0, -0.0), (0.0, 0.0), (-0.0, -0.0), (0.0, 0.0), (-0.0, -0.0), \
    (-0.0, 0.0), (0.0, -0.0), (-0.0, 0.0), (0.0, -0.0), (-0.0, 0.0), (0.0, -0.0), \
    (-0.0, 0.0), (0.0, -0.0), (nan, nan), (nan, nan), (nan, nan), (nan, nan), \
    (nan, nan), (nan, nan), (nan, nan), (nan, nan), (nan, nan), (nan, nan), (nan, nan), \
    (nan, nan), (nan, nan), (nan, nan), (nan, nan), (nan, nan), (1.0, 1.0), \
    (-2.0, -1.0), (6.0, 0.0), (-12.0, -0.0), (0.0, 3.0), (-1.0, -inf), (1, 0), (-1, 0), \
    (-2.0, 1.0), (1.0, -1.0), (-6.0, 0.0), (12.0, -0.0), (-1.0, inf), (0.0, -3.0), \
    (-1, 0), (1, 0), (0.0, 1e-300), (-1.0, -2.0), (0.0, 1e-300), (-1.0, -0.25), \
    (0.0, 1e-300), (-1.0, -inf), (0.0, 1e-300), (-1.0, -3.0), \
    (2500000000000000.0, 0.0), (-2500000000000000.0, -0.0), (1e+16, 0.0), \
    (-2e+16, -0.0), (0.0, 5000000000000000.0), (-1.0, -inf), (1666666666666666.0, 2.0), \
    (-1666666666666667.0, -1.0)]";

#[test]
fn float_floor_division_modulo_and_string_operators_match_cpython() {
    for (driver, reenter) in MODES {
        let mut vm = interpreter(driver, reenter, Quicken::On);
        let globals = namespace(&mut vm);
        run(
            &mut vm,
            globals,
            "V = [7.5, -7.5, 0.0, -0.0, 1e309, -1e309, 3, -3, 1e-300, 5e15]\nW = [2.0, -2.0, 0.5, -0.25, 1e309, -1e309, 3, -3]\ndef divmods():\n    return [(a // b, a % b) for a in V for b in W]\nfor _ in range(8):\n    floats = divmods()\nclass S(str):\n    def __rmod__(self, o): return 'R'\ndef fmt(n):\n    out = []\n    for i in range(n):\n        out.append(('x%s' % S('y'), '%d-%s' % (i, 'a'), 'a' + 'b'))\n    return out[-1]\nstrings = fmt(40)\n",
        )
        .expect("program");
        assert_eq!(shown(&mut vm, globals, "floats"), FLOATS);
        assert_eq!(shown(&mut vm, globals, "strings"), "('R', '39-a', 'ab')");
        for (source, expected) in [
            ("1.5 // 0.0", "ZeroDivisionError: division by zero"),
            ("1.5 % -0.0", "ZeroDivisionError: division by zero"),
        ] {
            assert_eq!(
                run(&mut vm, globals, source),
                Err(expected.to_owned()),
                "{source}"
            );
        }
    }
}

#[test]
fn builtin_getset_loads_quicken_and_keep_their_values() {
    for (driver, reenter) in MODES {
        for mode in QUICKEN {
            let mut vm = interpreter(driver, reenter, mode);
            let globals = namespace(&mut vm);
            run(
                &mut vm,
                globals,
                "def args(e):\n    return e.args\ndef cls(o):\n    return o.__class__\nclass Q: pass\nfor i in range(64):\n    a = args(KeyError(i))\n    c = cls(Q())\nq = Q()\nq.args = 5\nb = args(q)\n",
            )
            .expect("program");
            assert_eq!(shown(&mut vm, globals, "a"), "(63,)");
            assert_eq!(shown(&mut vm, globals, "c"), "<class 'core_caches.Q'>");
            assert_eq!(shown(&mut vm, globals, "b"), "5");
            if quickens(&vm) {
                assert!(has_form(
                    &mut vm,
                    globals,
                    "args",
                    Op::LOAD_ATTR,
                    Op::LOAD_ATTR_GETSET
                ));
            }
        }
    }
}

#[test]
fn method_loads_without_a_call_bind_and_respect_shadowing() {
    for (driver, reenter) in MODES {
        for mode in QUICKEN {
            let mut vm = interpreter(driver, reenter, mode);
            let globals = namespace(&mut vm);
            run(
                &mut vm,
                globals,
                "class P:\n    def m(self):\n        return 1\ndef get(o):\n    return o.m\ntotal = 0\nfor i in range(64):\n    total += get(P())()\nq = P()\nsame = get(q).__self__ is q\np = P()\np.m = lambda: 7\nshadowed = get(p)()\nP.m = lambda self: 3\nchanged = get(P())()\n",
            )
            .expect("program");
            assert_eq!(shown(&mut vm, globals, "total"), "64");
            assert_eq!(shown(&mut vm, globals, "same"), "True");
            assert_eq!(shown(&mut vm, globals, "shadowed"), "7");
            assert_eq!(shown(&mut vm, globals, "changed"), "3");
            if quickens(&vm) {
                assert!(has_form(
                    &mut vm,
                    globals,
                    "get",
                    Op::LOAD_ATTR,
                    Op::LOAD_ATTR_GETSET
                ));
            }
        }
    }
}

#[test]
fn polymorphic_attribute_stores_cover_inline_values_and_slots_and_respect_descriptors() {
    for (driver, reenter) in MODES {
        for mode in QUICKEN {
            let mut vm = interpreter(driver, reenter, mode);
            let globals = namespace(&mut vm);
            run(
                &mut vm,
                globals,
                "class A:\n    pass\nclass B(A):\n    pass\nclass S:\n    __slots__ = ('mark', 'other')\ndef set(o, v):\n    o.mark = v\nobjs = [A(), B(), S()]\nfor i in range(60):\n    for o in objs:\n        set(o, i)\nmarks = [o.mark for o in objs]\nlog = []\nclass D:\n    def __get__(self, o, t):\n        return 'd'\n    def __set__(self, o, v):\n        log.append(v)\nclass P(A):\n    mark = D()\np = P()\nset(p, 7)\nset(objs[1], 8)\nB.mark = D()\nset(objs[1], 9)\nafter = [objs[0].mark, objs[1].mark, objs[2].mark, p.mark, log]\n",
            )
            .expect("program");
            assert_eq!(shown(&mut vm, globals, "marks"), "[59, 59, 59]");
            assert_eq!(
                shown(&mut vm, globals, "after"),
                "[59, 'd', 59, 'd', [7, 9]]"
            );
            if quickens(&vm) {
                assert!(has_form(
                    &mut vm,
                    globals,
                    "set",
                    Op::STORE_ATTR,
                    Op::STORE_ATTR_POLY
                ));
            }
        }
    }
}

const APPENDS: &str = "\
def appends(n):
    out = []
    for i in range(n):
        out.append(i * 3)
        if i % 7 == 0:
            out.append(-i)
    return out
for _ in range(40):
    r = appends(50)
count = 0
for _ in r:
    count += 1
tail = r[-5:]
comp = [x * 2 for x in range(100) if x % 3]
head = comp[:5]
class L(list): pass
def sub(n):
    out = L()
    for i in range(n):
        out.append(i)
    return out
for _ in range(40):
    s = sub(5)
kind = type(s).__name__
def strings(seq):
    hits = 0
    for c in seq:
        if c == '\"' or c == 'long string value here!':
            hits += 1
        if c in {'a', 'b'} or c in {'z': 1}:
            hits += 10
    return hits
for _ in range(40):
    h = strings(['\"', 'a', 'z', 'q', 'long string value here!', 'long string value here?'])
class P:
    def f(self, a, b=5, c=7):
        return a + b + c
def calls(p, n):
    t = 0
    for i in range(n):
        t += p.f(i) + p.f(i, 1)
    return t
for _ in range(40):
    cs = calls(P(), 10)
def unpack(items):
    t = 0
    for a, b in items:
        t += a - b
    return t
for _ in range(40):
    u = unpack([(1, 2), [3, 4], (5, 6)])
";

#[test]
fn appends_string_compares_membership_defaults_and_unpacking_in_every_mode() {
    for (driver, reenter) in MODES {
        for mode in QUICKEN {
            let mut vm = interpreter(driver, reenter, mode);
            let globals = namespace(&mut vm);
            run(&mut vm, globals, APPENDS).expect("program");
            assert_eq!(shown(&mut vm, globals, "count"), "58");
            assert_eq!(shown(&mut vm, globals, "tail"), "[138, 141, 144, 147, -49]");
            assert_eq!(shown(&mut vm, globals, "head"), "[2, 4, 8, 10, 14]");
            assert_eq!(shown(&mut vm, globals, "s"), "[0, 1, 2, 3, 4]");
            assert_eq!(shown(&mut vm, globals, "kind"), "'L'");
            assert_eq!(shown(&mut vm, globals, "h"), "22");
            assert_eq!(shown(&mut vm, globals, "cs"), "290");
            assert_eq!(shown(&mut vm, globals, "u"), "-3");
        }
    }
}

#[test]
fn append_during_sort_and_unpack_errors_match_cpython() {
    for mode in QUICKEN {
        let mut vm = interpreter(vm::Driver::Threaded, false, mode);
        let globals = namespace(&mut vm);
        run(
            &mut vm,
            globals,
            "l = [3, 1, 2]\ndef key(x):\n    for i in range(10):\n        l.append(0)\n    return x\ndef up(x):\n    a, b = x\n    return a\nfor _ in range(40):\n    up((1, 2))\n",
        )
        .expect("definitions");
        for (source, expected) in [
            ("l.sort(key=key)", "ValueError: list modified during sort"),
            (
                "up((1, 2, 3))",
                "ValueError: too many values to unpack (expected 2, got 3)",
            ),
            (
                "up([1])",
                "ValueError: not enough values to unpack (expected 2, got 1)",
            ),
        ] {
            assert_eq!(
                run(&mut vm, globals, source),
                Err(expected.to_owned()),
                "{source}"
            );
        }
        assert_eq!(shown(&mut vm, globals, "l"), "[1, 2, 3]");
    }
}
