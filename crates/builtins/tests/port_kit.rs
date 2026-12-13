//! The port kit (ADR 0217): a native library module and its precompiled members, end to end.
//!
//! The test port is `colorsys` of the pinned standard library: Rust sets `__all__`, the three
//! constants and `rgb_to_yiq` (a native); the other functions are precompiled members placed
//! at the upstream lines. Each program compares the port with the source module the loader's
//! own `get_code` gives, so the expectations are the upstream file's.
//!
//! Budget: four Match interpreters, normal GC, each importing a few library modules.

mod support;

use std::sync::LazyLock;

use abi::Value;
use builtins::stdlib::port::members::{self, Members};
use objects::{Gc, MethodDef, NativeFn, PyResult, Rt, descr, dict, intern, list, number, string};
use vm::import::{LibraryPort, NativeStdlib, PortModule, register_port, set_native_stdlib};
use vm::{VmThread, call, function};

/// `colorsys.__doc__` of the pinned library.
const DOC: &str = "Conversion functions between RGB and other color systems.

This modules provides two functions for each color system ABC:

  rgb_to_abc(r, g, b) --> a, b, c
  abc_to_rgb(a, b, c) --> r, g, b

All inputs and outputs are triples of floats in the range [0.0...1.0]
(with the exception of I and Q, which covers a slightly larger range).
Inputs outside the valid range may cause exceptions or invalid outputs.

Supported color systems:
RGB: Red, Green, Blue components
YIQ: Luminance, Chrominance (used by composite video signals)
HLS: Hue, Luminance, Saturation
HSV: Hue, Saturation, Value
";

/// The members file of the test port: upstream `colorsys.py` from line 46 on, minus
/// `rgb_to_yiq`, with each function at its upstream line.
const MEMBERS_SOURCE: &str = r"# port: colorsys
# line 46
def yiq_to_rgb(y, i, q):
    # r = y + (0.27*q + 0.41*i) / (0.74*0.41 + 0.27*0.48)
    # b = y + (0.74*q - 0.48*i) / (0.74*0.41 + 0.27*0.48)
    # g = y - (0.30*(r-y) + 0.11*(b-y)) / 0.59

    r = y + 0.9468822170900693*i + 0.6235565819861433*q
    g = y - 0.27478764629897834*i - 0.6356910791873801*q
    b = y - 1.1085450346420322*i + 1.7090069284064666*q

    if r < 0.0:
        r = 0.0
    if g < 0.0:
        g = 0.0
    if b < 0.0:
        b = 0.0
    if r > 1.0:
        r = 1.0
    if g > 1.0:
        g = 1.0
    if b > 1.0:
        b = 1.0
    return (r, g, b)

# line 75
def rgb_to_hls(r, g, b):
    maxc = max(r, g, b)
    minc = min(r, g, b)
    sumc = (maxc+minc)
    rangec = (maxc-minc)
    l = sumc/2.0
    if minc == maxc:
        return 0.0, l, 0.0
    if l <= 0.5:
        s = rangec / sumc
    else:
        s = rangec / (2.0-maxc-minc)  # Not always 2.0-sumc: gh-106498.
    rc = (maxc-r) / rangec
    gc = (maxc-g) / rangec
    bc = (maxc-b) / rangec
    if r == maxc:
        h = bc-gc
    elif g == maxc:
        h = 2.0+rc-bc
    else:
        h = 4.0+gc-rc
    h = (h/6.0) % 1.0
    return h, l, s

def hls_to_rgb(h, l, s):
    if s == 0.0:
        return l, l, l
    if l <= 0.5:
        m2 = l * (1.0+s)
    else:
        m2 = l+s-(l*s)
    m1 = 2.0*l - m2
    return (_v(m1, m2, h+ONE_THIRD), _v(m1, m2, h), _v(m1, m2, h-ONE_THIRD))

def _v(m1, m2, hue):
    hue = hue % 1.0
    if hue < ONE_SIXTH:
        return m1 + (m2-m1)*hue*6.0
    if hue < 0.5:
        return m2
    if hue < TWO_THIRD:
        return m1 + (m2-m1)*(TWO_THIRD-hue)*6.0
    return m1

# line 125
def rgb_to_hsv(r, g, b):
    maxc = max(r, g, b)
    minc = min(r, g, b)
    rangec = (maxc-minc)
    v = maxc
    if minc == maxc:
        return 0.0, 0.0, v
    s = rangec / maxc
    rc = (maxc-r) / rangec
    gc = (maxc-g) / rangec
    bc = (maxc-b) / rangec
    if r == maxc:
        h = bc-gc
    elif g == maxc:
        h = 2.0+rc-bc
    else:
        h = 4.0+gc-rc
    h = (h/6.0) % 1.0
    return h, s, v

def hsv_to_rgb(h, s, v):
    if s == 0.0:
        return v, v, v
    i = int(h*6.0) # XXX assume int() truncates!
    f = (h*6.0) - i
    p = v*(1.0 - s)
    q = v*(1.0 - s*f)
    t = v*(1.0 - s*(1.0-f))
    i = i%6
    if i == 0:
        return v, t, p
    if i == 1:
        return q, v, p
    if i == 2:
        return p, v, t
    if i == 3:
        return p, q, v
    if i == 4:
        return t, p, v
    if i == 5:
        return v, p, q
";

static MEMBERS: LazyLock<Members> =
    LazyLock::new(|| members::compile(MEMBERS_SOURCE).expect("the test members prepare"));

/// The test port of `colorsys`.
static COLORSYS: LibraryPort = LibraryPort {
    name: "colorsys",
    doc: Some(DOC),
    imports: &[],
    natives: &[],
    exec: exec_colorsys,
};

/// The same port with two implementation imports.
static COLORSYS_WITH_IMPORTS: LibraryPort = LibraryPort {
    name: "colorsys",
    doc: Some(DOC),
    imports: &[("fractions", "fractions"), ("_shutil", "shutil")],
    natives: &[],
    exec: exec_colorsys,
};

static RGB_TO_YIQ: MethodDef = MethodDef::method(
    "rgb_to_yiq",
    NativeFn::Positional {
        min: 3,
        max: 3,
        f: rgb_to_yiq,
    },
);

/// `colorsys.rgb_to_yiq(r, g, b)` on floats, in the upstream order of operations.
fn rgb_to_yiq(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let r = number::as_f64(rt, args[0])?;
    let g = number::as_f64(rt, args[1])?;
    let b = number::as_f64(rt, args[2])?;
    let y = 0.30 * r + 0.59 * g + 0.11 * b;
    let i = 0.74 * (r - y) - 0.27 * (b - y);
    let q = 0.48 * (r - y) + 0.41 * (b - y);
    objects::tuple::from_slice(
        rt,
        &[Value::from_f64(y), Value::from_f64(i), Value::from_f64(q)],
    )
}

fn set(vm: &mut VmThread, target: &PortModule<'_>, name: &'static str, value: Value) -> PyResult<()> {
    let key = intern::intern_static(&mut vm.rt, name)?;
    dict::setitem(&mut vm.rt, target.namespace, key, value)
}

/// Builds `colorsys` in the upstream order.
fn exec_colorsys(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let all = list::from_slice(&mut vm.rt, &[])?;
    let entries = Gc::<list::List>::downcast(all).expect("a new list");
    for name in ["rgb_to_yiq", "yiq_to_rgb", "rgb_to_hls", "hls_to_rgb", "rgb_to_hsv", "hsv_to_rgb"] {
        let name = string::from_str(&mut vm.rt, name)?;
        list::append(&mut vm.rt, entries, name)?;
    }
    set(vm, target, "__all__", all)?;
    set(vm, target, "ONE_THIRD", Value::from_f64(1.0 / 3.0))?;
    set(vm, target, "ONE_SIXTH", Value::from_f64(1.0 / 6.0))?;
    set(vm, target, "TWO_THIRD", Value::from_f64(2.0 / 3.0))?;
    let function = descr::new_native_function(&mut vm.rt, &RGB_TO_YIQ, target.module)?;
    set(vm, target, "rgb_to_yiq", function)?;
    members::instantiate(vm, target, &MEMBERS)
}

/// An interpreter with builtins installed and `port` registered.
fn interpreter(port: &'static LibraryPort) -> Box<vm::Interpreter> {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    register_port(vm, port);
    interp
}

/// Runs `source` as a `__main__` program and returns its globals.
fn run(vm: &mut VmThread, source: &str) -> Gc<dict::Dict> {
    let unit = support::compile(vm, source, "<port kit>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<dict::Dict>::exact(globals).expect("dict");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("key");
    let main = string::from_str(&mut vm.rt, "__main__").expect("name");
    dict::setitem(&mut vm.rt, namespace, key, main).expect("__name__");
    let builtins = vm.builtins();
    let function = function::new(vm, code, globals, builtins).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    namespace
}

/// An interpreter with builtins whose heap verifies around every collection and fills what it
/// frees with poison, so a value read after a collection freed it fails at once.
fn poisoning_interpreter() -> Box<vm::Interpreter> {
    let mut config = support::config(vm::Driver::Match, false, false);
    config.gc_verify = true;
    let mut interp = support::start(config);
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    interp
}

/// The global `name` of `namespace`.
fn global(vm: &mut VmThread, namespace: Gc<dict::Dict>, name: &'static str) -> Value {
    let key = intern::intern_static(&mut vm.rt, name).expect("name");
    dict::lookup(&mut vm.rt, namespace, key).expect("lookup").expect("bound")
}

/// Imports the source module with the ports off and keeps it as `builtins.source`.
const SOURCE: &str = r"
import sys, builtins, colorsys
assert type(colorsys.rgb_to_yiq).__name__ == 'function'
builtins.source = colorsys
del sys.modules['colorsys']
";

/// Imports the port and compares it with `source`.
const PORTED: &str = r"
import sys, importlib, importlib.util, inspect, traceback
spec = source.__spec__
import colorsys
assert colorsys is not source
assert sys.modules['colorsys'] is colorsys
assert type(colorsys.rgb_to_yiq).__name__ == 'builtin_function_or_method'
assert colorsys.rgb_to_yiq.__module__ == 'colorsys'
assert 'colorsys' not in sys.builtin_module_names

# The source module's metadata.
assert list(vars(colorsys)) == list(vars(source)), (list(vars(colorsys)), list(vars(source)))
assert dir(colorsys) == dir(source)
for name in ('__name__', '__doc__', '__package__', '__file__', '__all__',
             'ONE_THIRD', 'ONE_SIXTH', 'TWO_THIRD'):
    assert getattr(colorsys, name) == getattr(source, name), name
assert not hasattr(colorsys, '__path__')
port_spec = colorsys.__spec__
assert (port_spec.name, port_spec.origin, port_spec.cached, port_spec.has_location) == \
    (spec.name, spec.origin, spec.cached, spec.has_location)
assert type(port_spec.loader) is type(spec.loader)
assert type(port_spec.loader).__name__ == 'SourceFileLoader'
assert colorsys.__loader__ is port_spec.loader
assert port_spec.loader.path == colorsys.__file__
assert inspect.getsource(colorsys) == inspect.getsource(source)

# Members: real functions with the port's globals, the upstream file and lines.
for name in ('yiq_to_rgb', 'rgb_to_hls', 'hls_to_rgb', '_v', 'rgb_to_hsv', 'hsv_to_rgb'):
    ported, upstream = getattr(colorsys, name), getattr(source, name)
    assert inspect.isfunction(ported), name
    assert ported.__globals__ is vars(colorsys), name
    assert ported.__module__ == 'colorsys' and ported.__qualname__ == name, name
    assert ported.__code__.co_filename == colorsys.__file__, name
    assert ported.__code__.co_firstlineno == upstream.__code__.co_firstlineno, name
    assert inspect.getsource(ported) == inspect.getsource(upstream), name
for args in ((0.2, 0.4, 0.6), (0.9, 0.1, 0.1), (0.5, 0.5, 0.5), (0.0, 1.0, 0.3)):
    for name in source.__all__:
        assert getattr(colorsys, name)(*args) == getattr(source, name)(*args), (name, args)
try:
    colorsys.hsv_to_rgb('x', 1.0, 1.0)
except TypeError as error:
    frame = traceback.extract_tb(error.__traceback__)[-1]
    assert (frame.filename, frame.lineno, frame.name) == (colorsys.__file__, 148, 'hsv_to_rgb'), frame
    assert frame.line == 'i = int(h*6.0) # XXX assume int() truncates!', frame.line
else:
    raise AssertionError('hsv_to_rgb accepted a str')

# A patched global is what the members read.
colorsys.ONE_THIRD = 0.0
assert colorsys.hls_to_rgb(0.5, 0.5, 0.5) != source.hls_to_rgb(0.5, 0.5, 0.5)

# reload runs the port again on the same module object.
colorsys.EXTRA = 1
before = colorsys.yiq_to_rgb
assert importlib.reload(colorsys) is colorsys
assert colorsys.EXTRA == 1 and colorsys.ONE_THIRD == source.ONE_THIRD
assert colorsys.yiq_to_rgb is not before and colorsys.yiq_to_rgb.__globals__ is vars(colorsys)
assert type(colorsys.rgb_to_yiq).__name__ == 'builtin_function_or_method'
assert colorsys.hls_to_rgb(0.5, 0.5, 0.5) == source.hls_to_rgb(0.5, 0.5, 0.5)

# exec_module of a fresh module from the same spec runs the port too.
fresh = importlib.util.module_from_spec(importlib.util.find_spec('colorsys'))
fresh.__spec__.loader.exec_module(fresh)
assert type(fresh.rgb_to_yiq).__name__ == 'builtin_function_or_method'
assert fresh.yiq_to_rgb.__globals__ is vars(fresh)

# The same file under another name, and runpy, execute the source.
other = importlib.util.spec_from_file_location('other_colorsys', colorsys.__file__)
alias = importlib.util.module_from_spec(other)
other.loader.exec_module(alias)
assert type(alias.rgb_to_yiq).__name__ == 'function'
import runpy
for run_name in (None, '__main__'):
    namespace = runpy.run_module('colorsys', run_name=run_name)
    assert type(namespace['rgb_to_yiq']).__name__ == 'function'
    assert namespace['__file__'] == colorsys.__file__
    assert namespace['rgb_to_yiq'].__code__.co_filename == colorsys.__file__
assert sys.modules['colorsys'] is colorsys
";

#[test]
fn a_port_builds_the_module_the_source_would() {
    let mut interp = interpreter(&COLORSYS);
    let vm = interp.main_context_mut();
    set_native_stdlib(vm, &NativeStdlib::Off).expect("switch");
    run(vm, SOURCE);
    set_native_stdlib(vm, &NativeStdlib::On).expect("switch");
    run(vm, PORTED);
}

/// Imports `colorsys` and checks whether the port or the source built it.
fn imported(ported: bool) -> String {
    format!(
        "import sys\nsys.modules.pop('colorsys', None)\nimport colorsys\n\
         assert (type(colorsys.rgb_to_yiq).__name__ == 'builtin_function_or_method') is {}\n",
        if ported { "True" } else { "False" }
    )
}

#[test]
fn the_switch_turns_ports_off() {
    let mut interp = interpreter(&COLORSYS);
    let vm = interp.main_context_mut();
    run(vm, &imported(true));
    for (setting, ported) in [
        (NativeStdlib::Off, false),
        (NativeStdlib::Except(vec!["colorsys".to_owned()]), false),
        (NativeStdlib::Except(vec!["json".to_owned(), "http.client".to_owned()]), true),
        (NativeStdlib::On, true),
    ] {
        set_native_stdlib(vm, &setting).expect("switch");
        run(vm, &imported(ported));
    }
}

#[test]
fn implementation_imports_wait_for_their_first_read() {
    let mut interp = interpreter(&COLORSYS_WITH_IMPORTS);
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
import sys
assert 'shutil' not in sys.modules and 'fractions' not in sys.modules
import colorsys
assert 'shutil' not in sys.modules and 'fractions' not in sys.modules
names = dir(colorsys)
assert '_shutil' in names and 'fractions' in names
assert '__getattr__' not in names and '__dir__' not in names
assert names == sorted(names)
assert '_shutil' not in vars(colorsys)
assert colorsys._shutil is sys.modules['shutil']
assert vars(colorsys)['_shutil'] is colorsys._shutil
from colorsys import fractions
assert fractions is sys.modules['fractions']
assert dir(colorsys) == names
try:
    colorsys.nope
except AttributeError as error:
    assert str(error) == "module 'colorsys' has no attribute 'nope'", str(error)
    assert error.name == 'nope' and error.obj is colorsys
else:
    raise AssertionError('colorsys.nope was found')
try:
    from colorsys import nope
except ImportError as error:
    assert str(error).startswith("cannot import name 'nope' from 'colorsys'"), str(error)
else:
    raise AssertionError('from colorsys import nope succeeded')
"#,
    );
}

/// Set in the child process of [`x2_stdlib_runs_every_module_from_source`].
const CHILD: &str = "X2_PORT_KIT_CHILD";

/// With `X2_STDLIB` set, even to the pinned directory itself, no port runs: the decision is
/// made once per process, so the check runs in a child process of this test binary.
#[test]
fn x2_stdlib_runs_every_module_from_source() {
    if std::env::var_os(CHILD).is_some() {
        let mut interp = interpreter(&COLORSYS);
        let vm = interp.main_context_mut();
        run(vm, &imported(false));
        return;
    }
    let status = std::process::Command::new(std::env::current_exe().expect("the test binary"))
        .args(["--exact", "x2_stdlib_runs_every_module_from_source", "--test-threads=1"])
        .env(CHILD, "1")
        .env("X2_STDLIB", vm::import::default_stdlib_path())
        .status()
        .expect("the child test runs");
    assert!(status.success(), "the child failed: {status}");
}

#[test]
fn members_files_are_checked() {
    let error = |source: &str| members::compile(source).expect_err(source);
    assert_eq!(error("def f(): pass\n"), "the first line must be `# port: <module>`");
    assert_eq!(
        error("# port: m\nX = 1\n"),
        "line 2: a members file holds only def, class, type, lambda assignment, import and if statements"
    );
    assert_eq!(
        error("# port: m\nX = Y = lambda: 1\n"),
        "line 2: a members file holds only def, class, type, lambda assignment, import and if statements"
    );
    assert!(members::compile("# port: m\nif X:\n    f = lambda: 1\nelse:\n    def f(): pass\ng = lambda: 2\n").is_ok());
    assert!(members::compile("# port: m\nclass C: pass\nC.f = lambda self: 1\ntype A = list[C]\n").is_ok());
    assert_eq!(
        error("# port: m\nC.f.g = lambda: 1\n"),
        "line 2: a members file holds only def, class, type, lambda assignment, import and if statements"
    );
    assert_eq!(
        error("# port: m\nif X:\n    def f(): pass\nelse:\n    Y = 1\n"),
        "line 5: a members file holds only def, class, type, lambda assignment, import and if statements"
    );
    assert_eq!(
        error("# port: m\n# line 10\ndef f(): pass\n# line 10\ndef g(): pass\n"),
        "line 4: `# line 10` goes back (line 10 is written)"
    );
    assert_eq!(
        error("# port: m\ndef f(): pass\nclass f: pass\n"),
        "m members: f is defined twice"
    );
    let members = members::compile(
        "# port: pkg.mod\n# line 7\n@decorate\nasync def f(): pass\nclass C: pass\n",
    )
    .expect("defs, decorated defs and classes are members");
    members::compile("# port: m\nif X:\n    def f(): pass\nelif Y:\n    class f: pass\n")
        .expect("upstream's conditional definitions are members");
    members::compile("# port: m\nimport a\nlazy from b import c as _c\n")
        .expect("upstream's imports, lazy ones included, are members");
    assert_eq!(members.module(), "pkg.mod");
}

/// `port::reorder` moves each global it orders within the namespace. Until Dec 13 it deleted
/// them and kept their values in a Rust `Vec`, which no collection scans, until it bound them
/// again: the collection started when rebinding grew the table freed them (`threading`'s
/// `_shutdown`, reached only through the module's globals, then crashed the interpreter's exit).
#[test]
fn reordered_globals_survive_a_collection_while_they_move() {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    // More globals than a table has spare entries, so moving them rebuilds it.
    static NAMES: LazyLock<Vec<String>> =
        LazyLock::new(|| (0..64).map(|index| format!("global{index}")).collect());
    let names: Vec<&'static str> = NAMES.iter().map(String::as_str).collect();
    let items = 0..64_i32;
    let namespace = dict::new(&mut vm.rt).expect("namespace");
    let namespace = Gc::<objects::dict::Dict>::exact(namespace).expect("a new dict");
    // Young lists only the namespace refers to, bound in the reverse order.
    vm.rt.heap_mut().collect();
    for (item, &name) in items.clone().zip(&names).rev() {
        let item = Value::int(i64::from(item)).expect("a small int");
        let value = list::from_slice(&mut vm.rt, &[item]).expect("list");
        let key = intern::intern_static(&mut vm.rt, name).expect("name");
        dict::setitem(&mut vm.rt, namespace, key, value).expect("bind");
    }
    vm.rt.heap_mut().set_stress(gc::Stress::On);
    let reordered = builtins::stdlib::port::reorder(vm, namespace, &names);
    vm.rt.heap_mut().set_stress(gc::Stress::Off);
    reordered.unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm.rt.heap().verify().expect("every global refers to a live object");
    let mut cursor = 0;
    for (item, &name) in items.zip(&names) {
        let (key, value) = dict::next_item(namespace, &mut cursor).expect("an entry per global");
        assert_eq!(key, intern::intern_static(&mut vm.rt, name).expect("name"));
        let value = Gc::<objects::list::List>::exact(value).expect("the bound list");
        assert_eq!(list::item_at(value, 0), Value::int(i64::from(item)));
    }
}

/// `port::ops::fstring` keeps the text of each part it formatted rooted while it formats the
/// next and joins them: a later part's `__format__` collecting may not free an earlier text.
#[test]
fn fstring_texts_survive_a_collection_while_later_parts_format() {
    let mut interp = poisoning_interpreter();
    let vm = interp.main_context_mut();
    let namespace = run(
        vm,
        r"
import gc
class Fresh:
    def __init__(self, n):
        self.n = n
    def __format__(self, spec):
        gc.collect()
        return 'part%d-%s' % (self.n, 'x' * self.n)
parts = (Fresh(1), ' ', Fresh(2), ' ', Fresh(3), ' ', Fresh(4))
",
    );
    let parts = global(vm, namespace, "parts");
    let parts = Gc::<objects::tuple::Tuple>::exact(parts).expect("a tuple");
    let parts = objects::tuple::as_slice(&parts).to_vec();
    let text = builtins::stdlib::port::ops::fstring(&mut vm.rt, &parts)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    assert_eq!(support::text(text), "part1-x part2-xx part3-xxx part4-xxxx");
}

/// Members of the class [`methods_install_keeps_every_replaced_function`] replaces.
static INSTALLED: [MethodDef; 3] = [
    MethodDef::method("a", NativeFn::Positional { min: 0, max: 0, f: installed }).with_any_receiver(),
    MethodDef::method("b", NativeFn::Positional { min: 0, max: 0, f: installed }).with_any_receiver(),
    MethodDef::method("c", NativeFn::Positional { min: 0, max: 0, f: installed }).with_any_receiver(),
];

/// The replaced functions of [`methods_install_keeps_every_replaced_function`].
static INSTALLED_ORIGINALS: vm::StateKey = vm::StateKey::new("port_kit.installed_originals");

/// The native that takes the replaced methods' places.
#[expect(clippy::unnecessary_wraps, reason = "the signature of a positional native")]
const fn installed(_rt: &mut Rt, _this: Value, _args: &[Value]) -> PyResult<Value> {
    Ok(Value::NONE)
}

/// `port::methods::install` keeps every Python function it replaces: a collection while it
/// swaps the methods (here the metaclass's `__setattr__`) may not free the ones already taken
/// out of the class before it keeps them.
#[test]
fn methods_install_keeps_every_replaced_function() {
    let mut interp = poisoning_interpreter();
    let vm = interp.main_context_mut();
    let namespace = run(
        vm,
        r"
import gc, types
class Collecting(type):
    def __setattr__(cls, name, value):
        super().__setattr__(name, value)
        gc.collect()
class Members(metaclass=Collecting):
    def a(self): return 'a'
    def b(self): return 'b'
    def c(self): return 'c'
module = types.ModuleType('members')
module_namespace = vars(module)
",
    );
    let class = global(vm, namespace, "Members");
    let module = global(vm, namespace, "module");
    let module_namespace = global(vm, namespace, "module_namespace");
    let target = PortModule {
        module,
        namespace: Gc::<dict::Dict>::exact(module_namespace).expect("a dict"),
        filename: "<port kit>",
    };
    let methods = [("a", &INSTALLED[0]), ("b", &INSTALLED[1]), ("c", &INSTALLED[2])];
    builtins::stdlib::port::methods::install(vm, &target, class, &methods, &INSTALLED_ORIGINALS)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm.rt.heap().verify().expect("every kept function is a live object");
    for (index, (name, _)) in methods.into_iter().enumerate() {
        let original = builtins::stdlib::port::methods::original(&mut vm.rt, &INSTALLED_ORIGINALS, index)
            .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
        let key = intern::intern_static(&mut vm.rt, "__name__").expect("name");
        let named = objects::attribute::getattr(&mut vm.rt, original, key)
            .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
        assert_eq!(support::text(named), name);
    }
}
