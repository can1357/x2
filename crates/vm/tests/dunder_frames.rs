//! Continuation frames for special methods (F5, `vm::dunder`): every kind, in both drivers,
//! with and without step re-entry, in every quickening mode. Expected values, error messages
//! and traceback lines were recorded with CPython 3.14.6 running the same source (the
//! `LINES` prelude included, module `__main__`).

mod support;

use std::fmt::Write as _;

use abi::Value;
use objects::dict::{self, Dict};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, Name, NativeFn, PyResult, Rt, descr, intern, tuple,
};
use support::{MODES, config, describe_pending, repr_of, start_vm as start};
use vm::{Quicken, VmConfig, VmThread, call, function};

const QUICKEN_MODES: [Quicken; 3] = [Quicken::On, Quicken::Off, Quicken::DeoptStress];

static BUILD_CLASS: MethodDef =
    MethodDef::method("__build_class__", NativeFn::Keywords(build_class));

fn build_class(rt: &mut Rt, _this: Value, args: &[Value], keywords: Value) -> PyResult<Value> {
    // SAFETY: the fixture always invokes this native callable on a VmThread runtime.
    vm::class::build_class(unsafe { VmThread::from_rt(rt) }, args, keywords)
}

static OBSERVE: MethodDef = MethodDef::method("observe", NativeFn::NoArgs(observe));

/// `observe()`: `(caller is an ENTRY frame, names of the live Python frames from the innermost,
/// depth == number of frames)`. Called from a special method, it tells whether the method runs
/// in a nested driver and what `sys._getframe` would walk.
fn observe(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    // SAFETY: the fixture binds this native callable only in a VmThread runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    // SAFETY: a native call publishes its live Python caller, whose header is complete.
    let ret = unsafe { vm::frame::header(vm.rt.th.base, abi::RET_SLOT) };
    let ret = abi::FrameRet::from_value(ret);
    let mut names = [Value::NONE; 8];
    let mut count = 0;
    for frame in vm.python_frames().take(names.len()) {
        names[count] = frame.function.code().name();
        count += 1;
    }
    let depth_matches = usize::try_from(vm.rt.th.depth).is_ok_and(|depth| depth == count);
    let names = tuple::from_slice(&mut vm.rt, &names[..count])?;
    let entry = Value::from_bool(ret.kind() == abi::FrameKind::Entry);
    tuple::from_slice(&mut vm.rt, &[entry, names, Value::from_bool(depth_matches)])
}

/// The helper every program starts with: a traceback as `(function name, line)` pairs.
const LINES: &str = r"def lines(tb):
    out = []
    while tb is not None:
        out.append((tb.tb_frame.f_code.co_name, tb.tb_lineno))
        tb = tb.tb_next
    return out
";

fn interpreter(settings: VmConfig) -> support::TestVm {
    let mut vm = start(settings);
    vm::callables::install(&mut vm).expect("callable attributes");
    vm::coro::install(&mut vm).expect("resumable protocols");
    vm::modules::install(&mut vm).expect("module attributes");
    vm::class::install(&mut vm).expect("class protocols");
    vm
}

/// Runs `LINES` + `body` as module `__main__` and returns `repr(result)`.
fn run(vm: &mut VmThread, body: &str) -> String {
    run_in(vm, body, "__main__")
}

/// Runs `LINES` + `body` as module `module` and returns `repr(result)`.
fn run_in(vm: &mut VmThread, body: &str, module: &'static str) -> String {
    let source = format!("{LINES}{body}");
    let unit = vm::source::compile(
        vm,
        source.as_bytes(),
        "<dunder-test>",
        &compiler::Options::default(),
    )
    .unwrap_or_else(|_| panic!("compile source: {}", describe_pending(vm)));
    let code = vm.load_code(&unit).expect("load");
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::downcast(globals).expect("dict");
    let bind = |vm: &mut VmThread, name: &'static str, value: Value| {
        let key = intern::intern_static(&mut vm.rt, name).expect("binding name");
        dict::setitem(&mut vm.rt, namespace, key, value).expect("binding");
    };
    let build =
        descr::new_native_function(&mut vm.rt, &BUILD_CLASS, Value::NONE).expect("build class");
    bind(vm, "__build_class__", build);
    let observer = descr::new_native_function(&mut vm.rt, &OBSERVE, Value::NONE).expect("observe");
    bind(vm, "observe", observer);
    bind(vm, "NotImplemented", Value::NOT_IMPLEMENTED);
    let module_name = intern::intern_static(&mut vm.rt, module).expect("module");
    let module_key = vm.rt.name(Name::DunderName);
    dict::setitem(&mut vm.rt, namespace, module_key, module_name).expect("module binding");
    for exc in [
        Exc::AttributeError,
        Exc::KeyError,
        Exc::OverflowError,
        Exc::RecursionError,
        Exc::StopIteration,
        Exc::TypeError,
        Exc::ValueError,
        Exc::ZeroDivisionError,
    ] {
        let ty = vm.rt.ty(exc.builtin());
        let (name, value) = (ty.name.get(), ty.value(&vm.rt));
        dict::setitem(&mut vm.rt, namespace, name, value).expect("exception binding");
    }
    for (name, builtin) in [
        ("int", BuiltinType::Int),
        ("list", BuiltinType::List),
        ("property", BuiltinType::Property),
    ] {
        let value = vm.rt.ty(builtin).value(&vm.rt);
        bind(vm, name, value);
    }
    let function = function::new(vm, code, globals, globals).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", describe_pending(vm)));
    let key = intern::intern_static(&mut vm.rt, "result").expect("key");
    let result = dict::lookup(&mut vm.rt, namespace, key)
        .expect("lookup")
        .expect("result");
    repr_of(vm, result)
}

/// Runs `body` in both drivers, with and without step re-entry, in every quickening mode.
fn check(body: &str, expected: &str) {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut settings = config(driver, step, false);
            settings.quicken = quicken;
            let mut vm = interpreter(settings);
            assert_eq!(
                run(&mut vm, body),
                expected,
                "{driver:?}, step re-entry {step}, {quicken:?}"
            );
        }
    }
}

/// `__bool__`/`__len__` in `BR_TRUE`, `BR_FALSE` and `NOT`, with the post-step errors.
const TRUTH: &str = r#"class B:
    def __init__(self, v):
        self.v = v
    def __bool__(self):
        return self.v
class L:
    def __init__(self, n):
        self.n = n
    def __len__(self):
        return self.n
class Both:
    def __bool__(self):
        return False
    def __len__(self):
        return 5
class Boom:
    def __bool__(self):
        raise ValueError("boom")
def probe(x):
    if x:
        return 1
    return 0
out = []
for v in (B(True), B(False), L(0), L(3), Both()):
    if v:
        out.append(1)
    else:
        out.append(0)
    out.append(not v)
    n = 0
    while v:
        n += 1
        if n == 3:
            v.v = False
            break
    out.append(n)
    out.append(1 if not v else 2)
errors = []
for bad in (B(1), B(None), L(-1), L("x"), L(2 ** 70)):
    try:
        probe(bad)
    except (TypeError, ValueError, OverflowError) as e:
        errors.append((e.__class__.__name__, e.args[0], lines(e.__traceback__)))
try:
    probe(Boom())
except ValueError as e:
    errors.append((e.args[0], lines(e.__traceback__)))
try:
    x = not B(3)
except TypeError as e:
    errors.append((e.args[0], lines(e.__traceback__)))
result = (out, errors)
"#;

const TRUTH_RESULT: &str = r#"([1, False, 3, 1, 0, True, 0, 1, 0, True, 0, 1, 1, False, 3, 2, 0, True, 0, 1], [('TypeError', 'B.__bool__() must return a bool, not int', [('<module>', 47), ('probe', 26)]), ('TypeError', 'B.__bool__() must return a bool, not NoneType', [('<module>', 47), ('probe', 26)]), ('ValueError', '__len__() should return >= 0', [('<module>', 47), ('probe', 26)]), ('TypeError', "'str' object cannot be interpreted as an integer", [('<module>', 47), ('probe', 26)]), ('OverflowError', "cannot fit 'int' into an index-sized integer", [('<module>', 47), ('probe', 26)]), ('boom', [('<module>', 51), ('probe', 26), ('__bool__', 24)]), ('B.__bool__() must return a bool, not int', [('<module>', 55)])])"#;

/// Python rich comparisons in `BR_CMP_*`, with `NotImplemented`, reflection and non-bool results.
const COMPARE: &str = r#"class C:
    def __init__(self, v):
        self.v = v
    def __eq__(self, other):
        return self.v == other.v
    def __lt__(self, other):
        return self.v < other.v
class N:
    def __eq__(self, other):
        return NotImplemented
    def __lt__(self, other):
        return NotImplemented
class R:
    def __init__(self, v):
        self.v = v
    def __gt__(self, other):
        return R2(self.v > other.v)
class R2:
    def __init__(self, v):
        self.v = v
    def __bool__(self):
        return self.v
class Sub(C):
    def __gt__(self, other):
        return True
class Boom:
    def __lt__(self, other):
        raise KeyError("lt")
class Bad:
    def __eq__(self, other):
        return B2()
class B2:
    def __bool__(self):
        return 2
out = []
pairs = ((C(1), C(1)), (C(1), C(2)), (C(2), C(1)))
for a, b in pairs:
    if a == b:
        out.append("eq")
    if a != b:
        out.append("ne")
    if a < b:
        out.append("lt")
    if not (a < b):
        out.append("nlt")
    if a > b:
        out.append("gt")
n = N()
if n == n:
    out.append("same")
if n == N():
    out.append("bad")
if n != N():
    out.append("ne-id")
if R(2) < R(1):
    out.append("reflected")
if C(1) < Sub(5):
    out.append("priority")
i = 0
while C(i) < C(3):
    i += 1
out.append(i)
errors = []
try:
    if n < n:
        pass
except TypeError as e:
    errors.append((e.args[0], lines(e.__traceback__)))
try:
    if Boom() < 1:
        pass
except KeyError as e:
    errors.append((e.args[0], lines(e.__traceback__)))
try:
    if Bad() == 1:
        pass
except TypeError as e:
    errors.append((e.args[0], lines(e.__traceback__)))
result = (out, errors)
"#;

const COMPARE_RESULT: &str = r#"(['eq', 'nlt', 'ne', 'lt', 'ne', 'nlt', 'gt', 'same', 'ne-id', 'priority', 3], [("'<' not supported between instances of 'N' and 'N'", [('<module>', 71)]), ('lt', [('<module>', 76), ('__lt__', 34)]), ('B2.__bool__() must return a bool, not int', [('<module>', 81)])])"#;

/// `__contains__` in `CMP_IN`, `CMP_NOT_IN` and `BR_CMP_*`.
const CONTAINS: &str = r#"class Box:
    def __init__(self, items):
        self.items = items
    def __contains__(self, item):
        return item in self.items
class Weird:
    def __contains__(self, item):
        return item
class Truthy:
    def __init__(self, v):
        self.v = v
    def __bool__(self):
        return self.v
class Boom:
    def __contains__(self, item):
        raise ValueError("contains " + item)
class Sub(list):
    def __contains__(self, item):
        return item == "sub"
out = []
box = Box([1, 2, 3])
for probe in (1, 4):
    out.append(probe in box)
    out.append(probe not in box)
    if probe in box:
        out.append("in")
    if probe not in box:
        out.append("not in")
w = Weird()
out.append(0 in w)
out.append("" in w)
out.append("x" in w)
out.append(Truthy(True) in w)
out.append(Truthy(False) not in w)
s = Sub([1])
out.append(1 in s)
out.append("sub" in s)
i = 0
while i not in Box([5]):
    i += 1
out.append(i)
errors = []
try:
    if "x" in Boom():
        pass
except ValueError as e:
    errors.append((e.args[0], lines(e.__traceback__)))
try:
    x = "y" not in Boom()
except ValueError as e:
    errors.append((e.args[0], lines(e.__traceback__)))
try:
    x = Truthy(3) in w
except TypeError as e:
    errors.append((e.args[0], lines(e.__traceback__)))
result = (out, errors)
"#;

const CONTAINS_RESULT: &str = r"([True, False, 'in', False, True, 'not in', False, False, True, True, True, False, True, 5], [('contains x', [('<module>', 50), ('__contains__', 22)]), ('contains y', [('<module>', 55), ('__contains__', 22)]), ('Truthy.__bool__() must return a bool, not int', [('<module>', 59)])])";

/// `__iter__`/`__next__` in `for` loops: exhaustion, `break`, generators, bad iterators.
const ITERATE: &str = r#"class It:
    def __init__(self, n):
        self.i = 0
        self.n = n
    def __iter__(self):
        return self
    def __next__(self):
        if self.i >= self.n:
            raise StopIteration
        self.i += 1
        return self.i
class Seq:
    def __init__(self, n):
        self.n = n
    def __iter__(self):
        return It(self.n)
class MyStop(StopIteration):
    pass
class SubStop:
    def __iter__(self):
        return self
    def __next__(self):
        raise MyStop(7)
class NotIter:
    def __iter__(self):
        return 5
class NoNext:
    def __iter__(self):
        return NoNext2()
class NoNext2:
    pass
class Fail:
    def __init__(self):
        self.i = 0
    def __iter__(self):
        return self
    def __next__(self):
        self.i += 1
        if self.i == 3:
            raise KeyError("next")
        return self.i
class IterFail:
    def __iter__(self):
        raise ZeroDivisionError("iter")
def gen(n):
    for x in It(n):
        yield x * 10
out = []
for x in It(3):
    out.append(x)
for x in Seq(2):
    for y in Seq(2):
        out.append((x, y))
for x in It(5):
    if x == 2:
        continue
    if x == 4:
        break
    out.append(-x)
for x in SubStop():
    out.append("never")
for x in gen(3):
    out.append(x)
out.append([x + 1 for x in It(3)])
total = 0
for x in It(500):
    total += x
out.append(total)
errors = []
for bad in (NotIter(), NoNext(), Fail(), IterFail()):
    try:
        for x in bad:
            out.append(x)
    except (TypeError, KeyError, ZeroDivisionError) as e:
        errors.append((e.__class__.__name__, e.args[0], lines(e.__traceback__)))
s = StopIteration("reused")
class Reuse:
    def __iter__(self):
        return self
    def __next__(self):
        raise s
for x in Reuse():
    pass
try:
    raise ValueError("outer")
except ValueError:
    for x in Reuse():
        pass
out.append(s.__context__ is None)
result = (out, errors)
"#;

const ITERATE_RESULT: &str = r"([1, 2, 3, (1, 1), (1, 2), (2, 1), (2, 2), -1, -3, 10, 20, 30, [2, 3, 4], 125250, 1, 2, False], [('TypeError', 'NotIter.__iter__() must return an iterator, not int', [('<module>', 78)]), ('TypeError', 'NoNext.__iter__() must return an iterator, not NoNext2', [('<module>', 78)]), ('KeyError', 'next', [('<module>', 78), ('__next__', 46)]), ('ZeroDivisionError', 'iter', [('<module>', 78), ('__iter__', 50)])])";

/// `__enter__`/`__exit__` in `with`: suppression, errors in either method.
const WITHS: &str = r#"log = []
class M:
    def __init__(self, name, suppress):
        self.name = name
        self.suppress = suppress
    def __enter__(self):
        log.append(("enter", self.name))
        return self.name + "!"
    def __exit__(self, kind, value, tb):
        if kind is None:
            log.append(("exit", self.name, value, tb))
        else:
            log.append(("exit", self.name, kind.__name__, value.args, tb.tb_lineno))
        return self.suppress
class BadEnter:
    def __enter__(self):
        raise KeyError("enter")
    def __exit__(self, kind, value, tb):
        log.append("never")
class BadExit:
    def __enter__(self):
        return self
    def __exit__(self, kind, value, tb):
        raise ZeroDivisionError("exit")
class NoExit:
    def __enter__(self):
        log.append("never")
class Truthy:
    def __init__(self, v):
        self.v = v
    def __bool__(self):
        return self.v
class Odd:
    def __enter__(self):
        return 1
    def __exit__(self, kind, value, tb):
        return Truthy(True)
with M("a", False) as v:
    log.append(v)
with M("b", True):
    raise ValueError("inside")
with M("c", False), M("d", False) as w:
    log.append(w)
with Odd():
    raise ValueError("odd")
def body():
    with M("e", False):
        return "ret"
log.append(body())
errors = []
for manager in (BadEnter(), BadExit(), NoExit()):
    try:
        with manager:
            log.append("body")
    except (KeyError, ZeroDivisionError, TypeError) as e:
        errors.append((e.__class__.__name__, e.args[0], lines(e.__traceback__)))
try:
    with M("f", False):
        raise ValueError("escapes")
except ValueError as e:
    errors.append((e.args[0], lines(e.__traceback__)))
result = (log, errors)
"#;

const WITHS_RESULT: &str = r#"([('enter', 'a'), 'a!', ('exit', 'a', None, None), ('enter', 'b'), ('exit', 'b', 'ValueError', ('inside',), 47), ('enter', 'c'), ('enter', 'd'), 'd!', ('exit', 'd', None, None), ('exit', 'c', None, None), ('enter', 'e'), ('exit', 'e', None, None), 'ret', 'body', ('enter', 'f'), ('exit', 'f', 'ValueError', ('escapes',), 65)], [('KeyError', 'enter', [('<module>', 59), ('__enter__', 23)]), ('ZeroDivisionError', 'exit', [('<module>', 59), ('__exit__', 30)]), ('TypeError', "'NoExit' object does not support the context manager protocol (missed __exit__ method)", [('<module>', 59)]), ('escapes', [('<module>', 65)])])"#;

/// `__neg__`, `__pos__`, `__invert__`.
const UNARY: &str = r#"class V:
    def __init__(self, v):
        self.v = v
    def __neg__(self):
        return V(-self.v)
    def __pos__(self):
        return ("pos", self.v)
    def __invert__(self):
        raise ValueError("invert")
class I(int):
    def __neg__(self):
        return "neg-int"
out = []
x = V(3)
out.append((-x).v)
out.append((--x).v)
out.append(+x)
out.append(-I(4))
out.append(+I(4))
errors = []
try:
    y = ~x
except ValueError as e:
    errors.append((e.args[0], lines(e.__traceback__)))
result = (out, errors)
"#;

const UNARY_RESULT: &str =
    r"([-3, 3, ('pos', 3), 'neg-int', 4], [('invert', [('<module>', 28), ('__invert__', 15)])])";

/// `__getattr__` fallbacks (`LOAD_ATTR`, `LOAD_METHOD`), `__setattr__`, `__delattr__`.
const ATTRS: &str = r#"log = []
class G:
    def __init__(self):
        self.real = 1
    def __getattr__(self, name):
        if name == "missing":
            raise AttributeError("no " + name)
        if name == "method":
            return lambda *args: ("called", args)
        return name + "!"
    @property
    def prop(self):
        raise AttributeError("from property")
    def meth(self):
        return "real method"
class S:
    def __setattr__(self, name, value):
        log.append(("set", name, value))
        self.__dict__[name] = value * 2
    def __delattr__(self, name):
        log.append(("del", name))
        if name == "nope":
            raise KeyError(name)
g = G()
out = [g.real, g.anything, g.prop, g.meth(), g.method(1, 2)]
s = S()
s.a = 5
s.b = "x"
out.append((s.a, s.b))
del s.a
out.append(s.a)
errors = []
try:
    g.missing
except AttributeError as e:
    errors.append((e.args[0], lines(e.__traceback__)))
try:
    g.missing()
except AttributeError as e:
    errors.append((e.args[0], lines(e.__traceback__)))
try:
    del s.nope
except KeyError as e:
    errors.append((e.args[0], lines(e.__traceback__)))
result = (out, log, errors)
"#;

const ATTRS_RESULT: &str = r"([1, 'anything!', 'prop!', 'real method', ('called', (1, 2)), (10, 'xx'), 10], [('set', 'a', 5), ('set', 'b', 'x'), ('del', 'a'), ('del', 'nope')], [('no missing', [('<module>', 40), ('__getattr__', 13)]), ('no missing', [('<module>', 44), ('__getattr__', 13)]), ('nope', [('<module>', 48), ('__delattr__', 29)])])";

/// The head of the `WIDE` program: classes with plain Python special methods and the start of
/// a function whose 300 locals push the tested registers past 255.
const WIDE_HEAD: &str = r"class B:
    def __init__(self, v):
        self.v = v
    def __bool__(self):
        return self.v
    def __eq__(self, other):
        return self.v == other
    def __contains__(self, item):
        return item == self.v
    def __iter__(self):
        return It(3)
class It:
    def __init__(self, n):
        self.n = n
    def __iter__(self):
        return self
    def __next__(self):
        if self.n == 0:
            raise StopIteration
        self.n -= 1
        return self.n
def f(x, y):
";

/// The tail of the `WIDE` program: wide `BR_FALSE`, `BR_TRUE`, `BR_CMP_VV` (`==`, `in`,
/// `not in`), `GET_ITER` and `ITER_NEXT`, whose continuations re-read a prefixed instruction.
const WIDE_TAIL: &str = r#"    v = x
    w = y
    out = []
    if v:
        out.append("t")
    else:
        out.append("f")
    if not v:
        out.append("not")
    if v == w:
        out.append("eq")
    if w in v:
        out.append("in")
    if w not in v:
        out.append("not in")
    for z in v:
        out.append(z)
    out.append(a0 + a299)
    return out
result = (f(B(True), True), f(B(False), 5))
"#;

const WIDE_RESULT: &str =
    r"(['t', 'eq', 'in', 2, 1, 0, 299], ['f', 'not', 'not in', 2, 1, 0, 299])";

/// Classes whose special methods recurse 3000 levels deep through one another: as frames of
/// one driver they need no native stack (a nested driver per call would exhaust the 1 MiB
/// native budget long before).
const DEEP_CLASSES: &str = r#"class Node:
    def __init__(self, child):
        self.child = child
    def __bool__(self):
        if self.child:
            return True
        return True
    def __eq__(self, other):
        if self.child == other:
            return True
        return True
    def __contains__(self, item):
        if item in self.child:
            return True
        return True
    def __neg__(self):
        return -self.child
    def __getattr__(self, name):
        return self.child.deep
    def __iter__(self):
        return self
    def __next__(self):
        for x in self.child:
            return x
        raise StopIteration
    def __enter__(self):
        with self.child as inner:
            return inner
    def __exit__(self, kind, value, tb):
        return False
class Leaf:
    def __eq__(self, other):
        return True
    def __contains__(self, item):
        return True
    def __neg__(self):
        return "leaf"
    deep = "leaf"
    def __iter__(self):
        return self
    def __next__(self):
        return "leaf"
    def __enter__(self):
        return "leaf"
    def __exit__(self, kind, value, tb):
        return False
def chain(leaf, depth):
    node = leaf
    i = 0
    while i < depth:
        node = Node(node)
        i += 1
    return node
"#;

/// The deep protocols whose entry does not depend on a cache site's warm-up.
const DEEP_PROTOCOLS: &str = r#"depth = 3000
out = []
if chain(None, depth):
    out.append("bool")
if chain(Leaf(), depth) == 1:
    out.append("eq")
if 1 in chain(Leaf(), depth):
    out.append("in")
out.append(-chain(Leaf(), depth))
with chain(Leaf(), depth) as v:
    out.append(v)
result = out
"#;

const DEEP_PROTOCOLS_RESULT: &str = r"['bool', 'eq', 'in', 'leaf', 'leaf']";

/// `__getattr__` and `__next__`: a warming site takes the native path, and the recursion would
/// run through that warming site at every level, so these run without quickening.
const DEEP_SITES: &str = r"depth = 3000
out = []
out.append(chain(Leaf(), depth).deep)
for x in chain(Leaf(), depth):
    out.append(x)
    break
result = out
";

const DEEP_SITES_RESULT: &str = r"['leaf', 'leaf']";

/// Every kind whose entry does not depend on a cache site's warm-up, observed from inside the
/// method: never an `ENTRY` frame, and the frames CPython's `sys._getframe` walks.
const FRAMES: &str = r"seen = []
class It:
    def __iter__(self):
        return self
    def __next__(self):
        raise StopIteration
class K:
    def __bool__(self):
        seen.append(observe())
        return True
    def __eq__(self, other):
        seen.append(observe())
        return True
    def __lt__(self, other):
        seen.append(observe())
        return False
    def __contains__(self, item):
        seen.append(observe())
        return True
    def __neg__(self):
        seen.append(observe())
        return 1
    def __iter__(self):
        seen.append(observe())
        return It()
    def __enter__(self):
        seen.append(observe())
        return self
    def __exit__(self, kind, value, tb):
        seen.append(observe())
        return False
def probe(k):
    if k:
        pass
    x = not k
    if k == k:
        pass
    y = k < k
    if 1 in k:
        pass
    z = 1 in k
    w = -k
    for i in k:
        pass
    with k:
        pass
probe(K())
result = seen
";

const FRAMES_RESULT: &str = r"[(False, ('__bool__', 'probe', '<module>'), True), (False, ('__bool__', 'probe', '<module>'), True), (False, ('__eq__', 'probe', '<module>'), True), (False, ('__lt__', 'probe', '<module>'), True), (False, ('__contains__', 'probe', '<module>'), True), (False, ('__contains__', 'probe', '<module>'), True), (False, ('__neg__', 'probe', '<module>'), True), (False, ('__iter__', 'probe', '<module>'), True), (False, ('__enter__', 'probe', '<module>'), True), (False, ('__exit__', 'probe', '<module>'), True)]";

/// The kinds whose canonical instruction first warms its attribute or iterator site (a
/// warm-up execution may still take the native path): observed after the sites settled.
const FRAMES_ATTRS: &str = r"seen = []
class A:
    def __getattr__(self, name):
        seen.append(observe())
        return lambda: name
    def __setattr__(self, name, value):
        seen.append(observe())
    def __delattr__(self, name):
        seen.append(observe())
class It:
    def __iter__(self):
        return self
    def __next__(self):
        seen.append(observe())
        raise StopIteration
def probe(a, it):
    a.x
    a.m()
    a.y = 1
    del a.z
    for i in it:
        pass
i = 0
while i < 2000:
    del seen[:]
    probe(A(), It())
    i += 1
result = seen
";

const FRAMES_ATTRS_RESULT: &str = r"[(False, ('__getattr__', 'probe', '<module>'), True), (False, ('__getattr__', 'probe', '<module>'), True), (False, ('__setattr__', 'probe', '<module>'), True), (False, ('__delattr__', 'probe', '<module>'), True), (False, ('__next__', 'probe', '<module>'), True)]";

#[test]
fn special_methods_run_as_frames_of_the_running_driver() {
    check(FRAMES, FRAMES_RESULT);
}

#[test]
fn attribute_and_next_hooks_run_as_frames_once_their_sites_settled() {
    for (driver, step) in MODES {
        let mut settings = config(driver, step, false);
        settings.quicken = Quicken::Off;
        let mut vm = interpreter(settings);
        assert_eq!(
            run(&mut vm, FRAMES_ATTRS),
            FRAMES_ATTRS_RESULT,
            "{driver:?}, step re-entry {step}"
        );
    }
}

#[test]
fn truth_tests_branch_and_write_from_the_continuation() {
    check(TRUTH, TRUTH_RESULT);
}

#[test]
fn compare_and_branch_resumes_the_rich_comparison_protocol() {
    check(COMPARE, COMPARE_RESULT);
}

#[test]
fn constant_left_branch_preserves_reflection_truth_and_short_circuit_order() {
    check(
        r#"events = []
class Probe:
    def __gt__(self, other):
        events.append(("gt", other))
        return self
    def __bool__(self):
        events.append("bool")
        return False
def operand():
    events.append("operand")
    return Probe()
def unreachable():
    raise ValueError("did not short circuit")
if not (7 < operand() < unreachable()):
    events.append("miss")
probe = operand()
events.append((11 < probe) is probe)
result = events
"#,
        "['operand', ('gt', 7), 'bool', 'miss', 'operand', ('gt', 11), True]",
    );
}

#[test]
fn membership_tests_run_contains_as_a_frame() {
    check(CONTAINS, CONTAINS_RESULT);
}

#[test]
fn for_loops_over_python_iterators_end_on_stop_iteration_from_the_frame() {
    check(ITERATE, ITERATE_RESULT);
}

#[test]
fn with_statements_run_enter_and_exit_as_frames() {
    check(WITHS, WITHS_RESULT);
}

#[test]
fn unary_operators_run_their_special_methods_as_frames() {
    check(UNARY, UNARY_RESULT);
}

#[test]
fn attribute_hooks_run_as_frames() {
    check(ATTRS, ATTRS_RESULT);
}

#[test]
fn wide_instructions_reread_their_operands_in_the_continuation() {
    let mut body = String::from(WIDE_HEAD);
    for index in 0..300 {
        writeln!(body, "    a{index} = {index}").expect("write to a string");
    }
    body.push_str(WIDE_TAIL);
    check(&body, WIDE_RESULT);
}

#[test]
fn deep_special_method_recursion_stays_in_one_driver() {
    let protocols = format!("{DEEP_CLASSES}{DEEP_PROTOCOLS}");
    let sites = format!("{DEEP_CLASSES}{DEEP_SITES}");
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut settings = config(driver, step, false);
            settings.quicken = quicken;
            settings.recursion_limit = 20_000;
            settings.stack_bytes = 8 << 20;
            let mut vm = interpreter(settings);
            let context = format!("{driver:?}, step re-entry {step}, {quicken:?}");
            assert_eq!(run(&mut vm, &protocols), DEEP_PROTOCOLS_RESULT, "{context}");
            if quicken == Quicken::Off {
                assert_eq!(run(&mut vm, &sites), DEEP_SITES_RESULT, "{context}");
            }
        }
    }
}

#[test]
fn continuation_frames_survive_collection_at_every_allocation() {
    let mut vm = interpreter(config(vm::Driver::Threaded, false, true));
    assert_eq!(run(&mut vm, TRUTH), TRUTH_RESULT);
    let mut vm = interpreter(config(vm::Driver::Match, true, true));
    assert_eq!(run(&mut vm, COMPARE), COMPARE_RESULT);
}

/// CPython names the type of a non-context-manager fully qualified (`%T`): the module is
/// omitted only for `builtins` and `__main__`.
const NOT_A_MANAGER: &str = r"class NoExit:
    def __enter__(self):
        return self
class NoEnter:
    def __exit__(self, *args):
        return False
messages = []
for manager in (NoExit(), NoEnter(), 5):
    try:
        with manager:
            pass
    except TypeError as e:
        messages.append(e.args[0])
result = messages
";

#[test]
fn context_manager_errors_name_the_type_fully_qualified() {
    let mut vm = interpreter(config(vm::Driver::Match, false, false));
    assert_eq!(
        run_in(&mut vm, NOT_A_MANAGER, "mod"),
        concat!(
            r#"["'mod.NoExit' object does not support the context manager protocol (missed "#,
            r#"__exit__ method)", "'mod.NoEnter' object does not support the context manager "#,
            r#"protocol (missed __enter__ method)", "'int' object does not support the context "#,
            r#"manager protocol (missed __exit__ method)"]"#
        )
    );
    assert_eq!(
        run(&mut vm, NOT_A_MANAGER),
        concat!(
            r#"["'NoExit' object does not support the context manager protocol (missed "#,
            r#"__exit__ method)", "'NoEnter' object does not support the context manager "#,
            r#"protocol (missed __enter__ method)", "'int' object does not support the context "#,
            r#"manager protocol (missed __exit__ method)"]"#
        )
    );
}
