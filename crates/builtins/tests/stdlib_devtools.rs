//! `doctest`, `pdb` and `unittest` (with `unittest.mock`) driven programmatically, and the
//! code-object API they and `types.coroutine` rely on (`code.replace`, `copy.replace`,
//! `types.CodeType`, `function.__code__`). Expectations recorded with CPython 3.14.6 by
//! running each program as `exec(compile(source, "<name>", "exec"), {"__name__": "__main__"})`
//! and printing `text`.
//!
//! Budget: two normally bootstrapped Match interpreters, no GC stress, no driver matrix.

mod support;

use abi::Value;
use objects::dict::Dict;
use objects::{Gc, dict, intern};
use vm::{VmThread, call, function};

fn interpreter() -> Box<vm::Interpreter> {
    configured(support::config(vm::Driver::Match, false, false))
}

fn configured(config: vm::VmConfig) -> Box<vm::Interpreter> {
    let mut interp = support::start(config);
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    interp
}

/// Runs `source` as `__main__` under `filename`; returns its globals.
fn execute(vm: &mut VmThread, source: &str, filename: &str) -> Value {
    let unit = support::compile(vm, source, filename);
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
    globals
}

/// `repr(globals[name])`.
fn global_repr(vm: &mut VmThread, globals: Value, name: &'static str) -> String {
    let key = intern::intern_static(&mut vm.rt, name).expect("key");
    let namespace = Gc::<Dict>::exact(globals).expect("dict");
    let value = dict::getitem(&mut vm.rt, namespace, key).expect("global");
    support::repr_of(vm, value)
}

/// `globals[name]`, a str.
fn global_text(vm: &mut VmThread, globals: Value, name: &'static str) -> String {
    let key = intern::intern_static(&mut vm.rt, name).expect("key");
    let namespace = Gc::<Dict>::exact(globals).expect("dict");
    let value = dict::getitem(&mut vm.rt, namespace, key).expect("global");
    support::text(value)
}

const DEVTOOLS: &str = r#"import sys
import doctest, io, linecache, pdb, types, unittest
from unittest import mock

results = []

# doctest over a module built from source
MOD = '''"""Module.

>>> add(2, 3)
5
"""

def add(a, b):
    """
    >>> add(1, 1)
    2
    >>> add(1, 2)
    4
    """
    return a + b
'''
module = types.ModuleType("dmod")
module.__file__ = "<dmod>"
linecache.cache["<dmod>"] = (len(MOD), None, MOD.splitlines(True), "<dmod>")
exec(compile(MOD, "<dmod>", "exec"), module.__dict__)
sys.modules["dmod"] = module
out = io.StringIO()
saved = sys.stdout
sys.stdout = out
try:
    outcome = doctest.testmod(module)
finally:
    sys.stdout = saved
results.append(("doctest", tuple(outcome), out.getvalue()))

# pdb driven by scripted commands
PROG = "x = 1\ny = x + 1\nz = y * 3\n"
linecache.cache["<prog>"] = (len(PROG), None, PROG.splitlines(True), "<prog>")
commands = io.StringIO("b 2\nc\nn\np x\np y\nq\n")
out = io.StringIO()
debugger = pdb.Pdb(stdin=commands, stdout=out, nosigint=True, readrc=False)
debugger.use_rawinput = False
try:
    debugger.run(compile(PROG, "<prog>", "exec"), {"__name__": "__main__"})
except SystemExit:
    pass
results.append(("pdb", out.getvalue()))

# unittest with mock
def cwd_name():
    import os
    return os.getcwd()

class Tiny(unittest.TestCase):
    def test_add(self):
        self.assertEqual(1 + 1, 2)
    def test_fail(self):
        self.assertEqual([1, 2], [1, 3])
    @mock.patch("os.getcwd", return_value="/patched")
    def test_patch(self, getcwd):
        self.assertEqual(cwd_name(), "/patched")
        getcwd.assert_called_once_with()
    def test_mock(self):
        m = mock.MagicMock()
        m.method(3, k=4)
        m.method.assert_called_with(3, k=4)
    @unittest.skip("not now")
    def test_skip(self):
        pass

stream = io.StringIO()
suite = unittest.defaultTestLoader.loadTestsFromTestCase(Tiny)
result = unittest.TextTestRunner(stream=stream, verbosity=2).run(suite)
text = "\n".join(line for line in stream.getvalue().splitlines() if not line.startswith("Ran "))
results.append(("unittest", result.testsRun, len(result.failures), len(result.skipped), text))
text = "\n".join(repr(item) for item in results)
"#;

const DEVTOOLS_TEXT: &str = r#"('doctest', (1, 3), '**********************************************************************\nFile "<dmod>", line 11, in dmod.add\nFailed example:\n    add(1, 2)\nExpected:\n    4\nGot:\n    3\n**********************************************************************\n1 item had failures:\n   1 of   2 in dmod.add\n***Test Failed*** 1 failure.\n')
('pdb', '> <prog>(1)<module>()\n-> x = 1\n(Pdb) Breakpoint 1 at <prog>:2\n(Pdb) > <prog>(2)<module>()\n-> y = x + 1\n(Pdb) > <prog>(3)<module>()\n-> z = y * 3\n(Pdb) 1\n(Pdb) 2\n(Pdb) ')
('unittest', 5, 1, 1, 'test_add (__main__.Tiny.test_add) ... ok\ntest_fail (__main__.Tiny.test_fail) ... FAIL\ntest_mock (__main__.Tiny.test_mock) ... ok\ntest_patch (__main__.Tiny.test_patch) ... ok\ntest_skip (__main__.Tiny.test_skip) ... skipped \'not now\'\n\n======================================================================\nFAIL: test_fail (__main__.Tiny.test_fail)\n----------------------------------------------------------------------\nTraceback (most recent call last):\n  File "<devtools>", line 59, in test_fail\nAssertionError: Lists differ: [1, 2] != [1, 3]\n\nFirst differing element 1:\n2\n3\n\n- [1, 2]\n?     ^\n\n+ [1, 3]\n?     ^\n\n\n----------------------------------------------------------------------\n\nFAILED (failures=1, skipped=1)')"#;

const CODE_REPLACE: &str = r#"import copy, sys, types
out = []
def f(a, b=2, *, c=3):
    x = a + b
    def g():
        return x
    return g
co = f.__code__
table = co.co_linetable
assert table
same = co.replace(co_linetable=table)
assert same.co_linetable == table
assert list(same.co_positions()) == list(co.co_positions())
fields = (
    "co_argcount", "co_posonlyargcount", "co_kwonlyargcount", "co_nlocals",
    "co_stacksize", "co_flags", "co_code", "co_consts", "co_names",
    "co_varnames", "co_filename", "co_name", "co_qualname", "co_firstlineno",
    "co_linetable", "co_exceptiontable", "co_freevars", "co_cellvars",
)
args = [getattr(co, field) for field in fields]
built = types.CodeType(*args)
assert built.co_linetable == table
assert list(built.co_positions()) == list(co.co_positions())
args[fields.index("co_firstlineno")] += 10
moved = types.CodeType(*args)
assert moved.co_linetable == table
assert list(moved.co_positions()) == [
    (None if line is None else line + 10,
     None if end_line is None else end_line + 10, col, end_col)
    for line, end_line, col, end_col in co.co_positions()
]
def describe(r):
    return (r is co, r.co_name, r.co_qualname, r.co_filename, r.co_firstlineno, r.co_flags,
            r.co_argcount, r.co_kwonlyargcount, r.co_nlocals, r.co_varnames, r.co_freevars,
            r.co_cellvars, r.co_names)
def attempt(label, *args, **kw):
    try:
        r = co.replace(*args, **kw)
        out.append((label,) + describe(r))
        return r
    except Exception as e:
        out.append((label, type(e).__name__, str(e)))
attempt("same")
attempt("flags", co_flags=co.co_flags | 0x100)
r = attempt("name", co_name="h", co_qualname="Q.h", co_filename="other.py", co_firstlineno=7)
out.append(("run renamed", types.FunctionType(r, globals(), None, (2,), kwdefaults={"c": 3})(1)(), co.co_name))
r = attempt("vars", co_varnames=("p", "q", "r", "s"), co_cellvars=("w",), co_nlocals=4, co_stacksize=1)
out.append(("run vars", types.FunctionType(r, globals(), "f2", (5,), kwdefaults={"r": 0})(1)()))
attempt("bad key", bogus=1)
attempt("positional", 1)
attempt("bad name", co_name=1)
attempt("bad qualname", co_qualname=None)
attempt("bad consts", co_consts=[1])
attempt("bad flags", co_flags="x")
attempt("big flags", co_flags=2**40)
attempt("bad line", co_firstlineno=-1)
attempt("nlocals", co_nlocals=9)
attempt("varnames count", co_varnames=("a", "b"))
attempt("non-string", co_varnames=(1, 2, 3, 4))
out.append(("copy.replace", copy.replace(co, co_name="z").co_name))
def k():
    return len([1])
kc = k.__code__.replace(co_names=("abs",))
try:
    types.FunctionType(kc, globals())()
except TypeError as e:
    out.append(("names", kc.co_names, str(e)))
def gen():
    yield 1
gc = gen.__code__.replace(co_flags=gen.__code__.co_flags | 0x100)
out.append(("iterable coroutine", gc.co_flags & 0x100, gen.__code__.co_flags & 0x100))
for args in [(), (1,) * 16, (1,) * 19]:
    try:
        types.CodeType(*args)
    except TypeError as e:
        out.append(("CodeType", str(e)))
try:
    types.CodeType(argcount=1)
except TypeError as e:
    out.append(("CodeType kw", str(e)))
def h():
    pass
for value in (5, f(1).__code__):
    try:
        h.__code__ = value
    except (TypeError, ValueError) as e:
        out.append(("__code__", type(e).__name__, str(e)))
text = "\n".join(repr(item) for item in out)
deviations = []
if sys.implementation.name != "cpython":
    consts = len(co.co_consts)
    for kw, expected in [
        (dict(co_consts=()), f"ValueError: code.replace(): x2 cannot change the number of constants (co_consts must keep {consts})"),
        (dict(co_code=b""), "NotImplementedError: CPython bytecode is not available for x2 code objects"),
        (dict(co_linetable=b"\x01"), "NotImplementedError: co_linetable: CPython line and exception tables are not available for x2 code objects"),
        (dict(co_argcount=5), "ValueError: code.replace(): x2 cannot change co_argcount of an existing code object"),
        (dict(co_flags=co.co_flags | 0x20), "ValueError: code.replace(): x2 cannot change the co_flags bits 0x20 of an existing code object"),
    ]:
        try:
            co.replace(**kw)
            deviations.append("no error")
        except Exception as e:
            deviations.append(f"{type(e).__name__}: {e}" == expected or f"{type(e).__name__}: {e}")
"#;

const CODE_REPLACE_TEXT: &str = r#"('same', False, 'f', 'f', '<code_replace>', 3, 3, 2, 1, 4, ('a', 'b', 'c', 'g'), (), ('x',), ())
('flags', False, 'f', 'f', '<code_replace>', 3, 259, 2, 1, 4, ('a', 'b', 'c', 'g'), (), ('x',), ())
('name', False, 'h', 'Q.h', 'other.py', 7, 3, 2, 1, 4, ('a', 'b', 'c', 'g'), (), ('x',), ())
('run renamed', 3, 'f')
('vars', False, 'f', 'f', '<code_replace>', 3, 3, 2, 1, 4, ('p', 'q', 'r', 's'), (), ('w',), ())
('run vars', 6)
('bad key', 'TypeError', "replace() got an unexpected keyword argument 'bogus'")
('positional', 'TypeError', 'replace() takes no positional arguments')
('bad name', 'TypeError', "replace() argument 'co_name' must be str, not int")
('bad qualname', 'TypeError', "replace() argument 'co_qualname' must be str, not None")
('bad consts', 'TypeError', "replace() argument 'co_consts' must be tuple, not list")
('bad flags', 'TypeError', "'str' object cannot be interpreted as an integer")
('big flags', 'OverflowError', 'Python int too large to convert to C int')
('bad line', 'ValueError', 'co_firstlineno must be a positive integer')
('nlocals', 'ValueError', 'code: co_nlocals != len(co_varnames)')
('varnames count', 'ValueError', 'code: co_varnames is too small')
('non-string', 'SystemError', 'non-string found in code slot')
('copy.replace', 'z')
('names', ('abs',), "bad operand type for abs(): 'list'")
('iterable coroutine', 256, 0)
('CodeType', 'code expected at least 16 arguments, got 0')
('CodeType', 'code() argument 7 must be bytes, not int')
('CodeType', 'code expected at most 18 arguments, got 19')
('CodeType kw', 'code() takes no keyword arguments')
('__code__', 'TypeError', '__code__ must be set to a code object')
('__code__', 'ValueError', 'h() requires a code object with 0 free vars, not 1')"#;

#[test]
fn doctest_pdb_and_unittest_with_mock_match_cpython() {
    support::deep(|| {
        let mut interp = configured(support::deep_config());
        let vm = interp.main_context_mut();
        let globals = execute(vm, DEVTOOLS, "<devtools>");
        assert_eq!(global_text(vm, globals, "text"), DEVTOOLS_TEXT);
    });
}

#[test]
fn code_replace_runs_and_reports_like_cpython() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    let globals = execute(vm, CODE_REPLACE, "<code_replace>");
    assert_eq!(global_text(vm, globals, "text"), CODE_REPLACE_TEXT);
    // What x2 cannot replace fails with the errors ADR 0036 names (CPython accepts these).
    assert_eq!(
        global_repr(vm, globals, "deviations"),
        "[True, True, True, True, True]"
    );
}
