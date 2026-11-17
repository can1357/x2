//! PEP 810 explicit lazy imports, against CPython 3.15.2.
//!
//! Every program below passes unchanged on the oracle (`python3.15 -S`, run as `__main__` in a
//! fresh module whose globals hold `root`, the fixture directory, and compiled with the filename
//! `<lazy test>`). Fixture modules log their execution to `builtins.LOG`.
//!
//! Budget: one interpreter per test; only the small loop program runs under GC stress.

mod support;

use objects::dict::{self, Dict};
use objects::{Gc, intern, string};
use std::sync::atomic::{AtomicU64, Ordering};
use vm::{VmThread, call, function, module};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// The fixture package tree, relative to `root`.
const FILES: &[(&str, &str)] = &[
    (
        "lz_a.py",
        "__import__('builtins').LOG.append('lz_a')\nX = 1\n",
    ),
    (
        "lz_b.py",
        "__import__('builtins').LOG.append('lz_b')\ndef f():\n    return 2\n",
    ),
    (
        "lz_pkg/__init__.py",
        "__import__('builtins').LOG.append('lz_pkg')\nA = 1\n",
    ),
    (
        "lz_pkg/sub/__init__.py",
        "__import__('builtins').LOG.append('lz_pkg.sub')\nB = 2\n",
    ),
    (
        "lz_pkg/m.py",
        "__import__('builtins').LOG.append('lz_pkg.m')\nC = 3\n",
    ),
    (
        "lz_bad.py",
        "__import__('builtins').LOG.append('lz_bad')\nraise ImportError('boom')\n",
    ),
    (
        "lz_cycle.py",
        "import __main__\n__import__('builtins').LOG.append('in lz_cycle')\n__main__.lz_cycle\n",
    ),
    (
        "lz_getattr.py",
        "def __getattr__(name):\n    return 'dyn:' + name\nlazy import lz_a\nlazy from lz_pkg import m\n",
    ),
    ("lz_star.py", "lazy import lz_b\n__all__ = ['lz_b']\n"),
];

/// Writes the fixture tree into a fresh directory and returns its path.
fn fixture() -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!(
        "x2-lazy-imports-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    for (name, text) in FILES {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("fixture directory");
        std::fs::write(path, text).expect("fixture module");
    }
    root
}

/// Runs `source` as `__main__` (registered in `sys.modules`) with `root` bound.
fn run(source: &str, gc_stress: bool) {
    let root = fixture();
    let mut vm = support::start(support::config(vm::Driver::Match, false, gc_stress));
    builtins::install(&mut vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(&mut vm)));
    execute(&mut vm, source, root.to_str().expect("UTF-8 path"));
    let _ = std::fs::remove_dir_all(root);
}

fn execute(vm: &mut VmThread, source: &str, root: &str) {
    let unit = support::compile(vm, source, "<lazy test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let name = intern::intern_static(&mut vm.rt, "__main__").expect("name");
    let main = module::new(&mut vm.rt, name).expect("module");
    let globals = module::namespace(main);
    let builtins_key = intern::intern_static(&mut vm.rt, "__builtins__").expect("key");
    let builtins = vm.builtins();
    dict::setitem(&mut vm.rt, globals, builtins_key, builtins).expect("builtins");
    let root_key = intern::intern_static(&mut vm.rt, "root").expect("key");
    let root = string::from_str(&mut vm.rt, root).expect("root");
    dict::setitem(&mut vm.rt, globals, root_key, root).expect("root");
    let modules = Gc::<Dict>::exact(vm.modules()).expect("sys.modules");
    let main_value = main.value(&vm.rt);
    dict::setitem(&mut vm.rt, modules, name, main_value).expect("register __main__");
    let globals = globals.value(&vm.rt);
    let func = function::new(vm, code, globals, vm.builtins()).expect("function");
    call::run_with_locals(vm, func, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

const BINDING: &str = r#"import sys, builtins
builtins.LOG = []
sys.path.insert(0, root)
lazy import lz_a
assert builtins.LOG == []
assert 'lz_a' not in sys.modules
assert 'lz_a' in sys.lazy_modules
assert type(sys.lazy_modules) is set
def peek(name):
    return globals()[name]
lz = peek('lz_a')
T = type(peek('lz_a'))
assert T.__name__ == 'lazy_import' and T.__qualname__ == 'lazy_import'
assert T.__module__ == 'builtins'
assert repr(T) == "<class 'lazy_import'>"
assert repr(peek('lz_a')) == "<lazy_import 'lz_a'>" == str(peek('lz_a'))
assert peek('lz_a') is peek('lz_a')
assert T.__doc__.startswith('Represents a lazy import that will be resolved on first use.')
assert T.resolve.__doc__ == 'Resolve the lazy import and return the imported object.'
assert sorted(set(dir(peek('lz_a'))) - set(dir(object()))) == ['resolve']
def errors():
    lz = globals()['lz_a']
    out = []
    try:
        lz.foo
    except AttributeError as e:
        out.append(str(e))
    try:
        lz.foo = 1
    except AttributeError as e:
        out.append(str(e))
    try:
        type(lz)()
    except TypeError as e:
        out.append(str(e))
    try:
        class S(type(lz)): pass
    except TypeError as e:
        out.append(str(e))
    import weakref
    try:
        weakref.ref(lz)
    except TypeError as e:
        out.append(str(e))
    return out
assert errors() == [
    "cannot access attribute 'foo' on unresolved lazy import 'lz_a'",
    "'lazy_import' object has no attribute 'foo' and no __dict__ for setting new attributes",
    "cannot create 'lazy_import' instances",
    "type 'lazy_import' is not an acceptable base type",
    "cannot create weak reference to 'lazy_import' object",
], errors()
# Plain dictionary reads never reify.
d = globals()
assert type(d.get('lz_a')) is T
assert [type(v) for k, v in d.items() if k == 'lz_a'] == [T]
assert type(dict(d)['lz_a']) is T
assert 'lz_a' in dir()
assert builtins.LOG == [] and 'lz_a' not in sys.modules
# Loading any global that holds the placeholder reifies that binding only.
alias = globals()['lz_a']
assert type(globals()['alias']) is T
alias
assert builtins.LOG == ['lz_a']
assert type(globals()['alias']).__name__ == 'module'
assert type(globals()['lz_a']) is T
assert 'lz_a' in sys.modules and 'lz_a' not in sys.lazy_modules
assert lz_a.X == 1 and type(globals()['lz_a']).__name__ == 'module'
assert lz_a is sys.modules['lz_a'] is alias
assert builtins.LOG == ['lz_a']
# resolve() returns the module without rebinding.
lazy import lz_b
def resolve_it():
    p = globals()['lz_b']
    m = p.resolve()
    return m, p, globals()['lz_b'] is p, p.resolve() is m
m, p, same, again = resolve_it()
assert same and again and m.f() == 2 and builtins.LOG == ['lz_a', 'lz_b']
del m, p
# A function's global load reifies the module global.
lazy import lz_pkg.m as lm
def use():
    return lm.C
assert use() == 3 and type(globals()['lm']).__name__ == 'module'
assert builtins.LOG == ['lz_a', 'lz_b', 'lz_pkg', 'lz_pkg.m']
# Rebinding and deleting never import.
lazy import lz_bad
lz_bad = 5
lazy import lz_bad
del lz_bad
assert 'lz_bad' not in sys.modules and 'lz_bad' in sys.lazy_modules
# Another module's attribute access reifies in this module's dict.
lazy import lz_star
mod = sys.modules['__main__']
assert type(mod.lz_star).__name__ == 'module'
assert type(globals()['lz_star']).__name__ == 'module'
assert type(vars(mod.lz_star)['lz_b']) is T
assert mod.lz_star.lz_b.f() == 2 and type(vars(mod.lz_star)['lz_b']).__name__ == 'module'
# object.__getattribute__ bypasses the module hook.
lazy import lz_pkg.sub as ls
assert type(object.__getattribute__(mod, 'ls')) is T
assert getattr(mod, 'ls').B == 2
"#;

const PACKAGES: &str = r#"import sys, builtins
builtins.LOG = []
sys.path.insert(0, root)
def mine():
    return sorted(n for n in sys.lazy_modules if n.startswith('lz_'))
def peek(name):
    return globals()[name]
lazy import lz_pkg.sub
assert repr(peek('lz_pkg')) == "<lazy_import 'lz_pkg.sub'>"
assert mine() == ['lz_pkg.sub']
assert lz_pkg.A == 1
assert builtins.LOG == ['lz_pkg'] and 'lz_pkg.sub' not in sys.modules
assert mine() == ['lz_pkg.sub']
assert 'sub' not in vars(lz_pkg)
assert lz_pkg.sub.B == 2
assert builtins.LOG == ['lz_pkg', 'lz_pkg.sub'] and mine() == []
assert vars(lz_pkg)['sub'] is sys.modules['lz_pkg.sub']
lazy from lz_pkg import m, A, nothing
assert repr(peek('m')) == "<lazy_import 'lz_pkg.m'>"
assert repr(peek('nothing')) == "<lazy_import 'lz_pkg.nothing'>"
assert type(peek('A')) is int
assert mine() == ['lz_pkg.m', 'lz_pkg.nothing'], mine()
assert m.C == 3
assert builtins.LOG == ['lz_pkg', 'lz_pkg.sub', 'lz_pkg.m'] and mine() == ['lz_pkg.nothing']
try:
    nothing
except ImportError as e:
    assert str(e).startswith("cannot import name 'nothing' from 'lz_pkg' ("), str(e)
    assert e.name == 'lz_pkg'
    assert str(e.__cause__) == "lazy import of 'lz_pkg.nothing' raised an exception during resolution"
else:
    raise AssertionError('missing name')
lazy import lz_pkg.sub as s2
assert repr(peek('s2')) == "<lazy_import 'lz_pkg.sub'>"
assert s2 is sys.modules['lz_pkg.sub']
lazy from lz_pkg.sub import B, C2
assert type(peek('B')) is int
assert repr(peek('C2')) == "<lazy_import 'lz_pkg.sub.C2'>"
lazy import lz_a as la
assert repr(peek('la')) == "<lazy_import 'lz_a'>"
assert mine() == ['lz_a', 'lz_pkg.nothing', 'lz_pkg.sub.C2'], mine()
root_placeholder = builtins.__lazy_import__('lz_a', globals(), None, ('X', 'Y'))
assert type(globals()['root_placeholder']).__name__ == 'lazy_import'
assert mine() == ['lz_a', 'lz_a.X', 'lz_a.Y', 'lz_pkg.nothing', 'lz_pkg.sub.C2'], mine()
assert repr(globals()['root_placeholder']) == "<lazy_import 'lz_a...'>"
root_placeholder
assert builtins.LOG[-1] == 'lz_a' and type(globals()['root_placeholder']).__name__ == 'module'
assert mine() == ['lz_a.X', 'lz_a.Y', 'lz_pkg.nothing', 'lz_pkg.sub.C2'], mine()
try:
    exec('lazy from . import x')
except ImportError as e:
    assert str(e) == 'attempted relative import with no known parent package'
# A module already loaded still gets a placeholder; `lazy from` takes the attribute.
lazy import lz_a as again
assert type(peek('again')).__name__ == 'lazy_import'
lazy from lz_a import X as ax
assert peek('ax') == 1
assert again is sys.modules['lz_a']
# sys.modules deletion between import and use: the module is imported afresh.
lazy import lz_b
del sys.modules['lz_a']
lazy import lz_a as fresh
assert fresh.X == 1 and builtins.LOG.count('lz_a') == 2
sys.modules['lz_b'] = 'replaced'
assert lz_b == 'replaced'
"#;

const ERRORS: &str = r#"import sys, builtins
builtins.LOG = []
sys.path.insert(0, root)
lazy import lz_bad
def peek(name):
    return globals()[name]
for attempt in range(2):
    try:
        lz_bad
    except ImportError as e:
        assert str(e) == 'boom' and type(e) is ImportError
        cause = e.__cause__
        assert type(cause) is ImportError
        assert str(cause) == "lazy import of 'lz_bad' raised an exception during resolution"
        assert e.__suppress_context__ is True
        assert cause.__traceback__.tb_lineno == 4
        assert cause.__traceback__.tb_frame.f_code.co_name == '<module>'
        assert cause.__traceback__.tb_next is None
        assert getattr(e, '__notes__', None) is None
    else:
        raise AssertionError('lz_bad imported')
    assert type(peek('lz_bad')).__name__ == 'lazy_import'
assert builtins.LOG == ['lz_bad', 'lz_bad'], builtins.LOG
assert 'lz_bad' in sys.lazy_modules and 'lz_bad' not in sys.modules
lazy import lz_missing
try:
    lz_missing
except ModuleNotFoundError as e:
    assert e.name == 'lz_missing'
    assert str(e.__cause__) == "lazy import of 'lz_missing' raised an exception during resolution"
# A handled exception is the context: the declaration becomes a note instead.
try:
    raise KeyError('handled')
except KeyError:
    try:
        lz_missing
    except ModuleNotFoundError as e:
        assert e.__cause__ is None and type(e.__context__) is KeyError
        assert e.__notes__ == ["lazy import of 'lz_missing' declared in <module> at <lazy test>:25"], e.__notes__
# A lazy import resolving itself is a cycle.
lazy import lz_cycle
try:
    lz_cycle
except ImportError as e:
    assert type(e).__name__ == 'ImportCycleError' and type(e) is ImportCycleError
    assert str(e) == "cannot import name 'lz_cycle' (most likely due to a circular import)"
    assert e.name == 'lz_cycle' and e.path is None
    assert str(e.__cause__) == "lazy import of 'lz_cycle' raised an exception during resolution"
assert ImportCycleError.__mro__[1] is ImportError
assert ImportCycleError.__doc__ == 'Import produces a cycle.'
assert builtins.LOG[-1] == 'in lz_cycle'
# __import__ and __lazy_import__ are looked up in builtins.
saved = builtins.__import__
del builtins.__import__
lazy import lz_a
try:
    lz_a
except ImportError as e:
    assert str(e) == '__import__ not found'
builtins.__import__ = saved
saved = builtins.__lazy_import__
del builtins.__lazy_import__
try:
    exec('lazy import lz_a as la')
except ImportError as e:
    assert str(e) == '__lazy_import__ not found'
builtins.__lazy_import__ = saved
calls = []
def hook(*args):
    calls.append((args[0], args[2] is args[1], args[3], args[4]))
    return 7
builtins.__lazy_import__ = hook
lazy import lz_a as hooked
try:
    exec('lazy from lz_pkg import m as hooked_m')
except ImportError as e:
    assert str(e) == "cannot import name 'm' from '<unknown module name>' (unknown location)", str(e)
builtins.__lazy_import__ = saved
assert globals()['hooked'] == 7
assert calls == [('lz_a', True, None, 0), ('lz_pkg', True, ('m',), 0)], calls
assert 'hooked_m' not in globals()
"#;

const MODES: &str = r#"import sys, builtins
builtins.LOG = []
sys.path.insert(0, root)
def kind(name, namespace=None):
    return type((namespace or globals())[name]).__name__
def error(f, *args, **kwargs):
    try:
        f(*args, **kwargs)
    except Exception as e:
        return f'{type(e).__name__}: {e}'
assert sys.get_lazy_imports() == 'normal' and sys.get_lazy_imports_filter() is None
assert sys.flags.lazy_imports == -1
assert error(sys.set_lazy_imports, 'none') == "ValueError: mode must be 'normal' or 'all'"
assert error(sys.set_lazy_imports, 1) == "TypeError: mode must be a string: 'normal' or 'all'"
assert error(sys.set_lazy_imports) == "TypeError: set_lazy_imports() missing required argument 'mode' (pos 1)"
assert error(sys.set_lazy_imports_filter, 1) == 'ValueError: filter provided but is not callable'
assert error(sys.set_lazy_imports_filter) == "TypeError: set_lazy_imports_filter() missing required argument 'filter' (pos 1)"
# __lazy_modules__ makes plain module-level imports of the listed names lazy.
__lazy_modules__ = ['lz_a', 'lz_pkg.sub', 'lz_b']
import lz_a
import lz_pkg.sub
from lz_pkg import m
try:
    import lz_b
except ImportError:
    pass
assert (kind('lz_a'), kind('lz_pkg'), kind('m'), kind('lz_b')) == ('lazy_import', 'lazy_import', 'module', 'module')
def inner():
    import lz_a as q
    return type(q).__name__
assert inner() == 'module'
class C:
    import lz_pkg.sub as q
assert type(C.__dict__['q']).__name__ == 'module'
exec('import lz_a as via_exec')
assert kind('via_exec') == 'lazy_import'
del __lazy_modules__
# The filter sees (importer, absolute name, fromlist) and can veto.
seen = []
def veto(importer, name, fromlist):
    seen.append((importer, name, fromlist))
    return name != 'lz_b'
sys.set_lazy_imports_filter(veto)
assert sys.get_lazy_imports_filter() is veto
lazy import lz_pkg.m as f1
lazy import lz_b as f2
lazy from lz_pkg import A as f3, sub as f4
assert seen == [('__main__', 'lz_pkg.m', None), ('__main__', 'lz_b', None), ('__main__', 'lz_pkg', ('A', 'sub'))], seen
assert (kind('f1'), kind('f2'), kind('f3'), kind('f4')) == ('lazy_import', 'module', 'int', 'module')
sys.set_lazy_imports_filter(None)
# Mode 'all': eligible module-level imports become lazy.
sys.set_lazy_imports(mode='all')
assert sys.get_lazy_imports() == 'all'
import lz_pkg.m as all1
def g():
    import lz_pkg as local
    return type(local).__name__
assert g() == 'module'
try:
    import lz_star as all2
except ImportError:
    pass
with open(root + '/lz_a.py'):
    import lz_pkg.sub as all3
from lz_star import *
assert (kind('all1'), kind('all2'), kind('all3'), kind('lz_b')) == ('lazy_import', 'module', 'lazy_import', 'module')
sys.set_lazy_imports('normal')
import lz_pkg as eager
assert kind('eager') == 'module'
# __lazy_import__ checks its arguments like CPython.
assert error(builtins.__lazy_import__) == "TypeError: __lazy_import__() missing required argument 'name' (pos 1)"
assert error(builtins.__lazy_import__, 'a', 'b', 'c', 'd', 'e', 'f') == 'TypeError: __lazy_import__() takes at most 5 arguments (6 given)'
assert error(builtins.__lazy_import__, 'a', foo=1) == "TypeError: __lazy_import__() got an unexpected keyword argument 'foo'"
assert error(builtins.__lazy_import__, 'a', None) == 'TypeError: expect dict for globals, got NoneType'
assert error(builtins.__lazy_import__, 'a', {}) == 'ValueError: unable to get builtins for lazy import'
assert error(builtins.__lazy_import__, 1, globals()) == 'TypeError: module name must be a string, got int'
assert error(builtins.__lazy_import__, 'a', globals(), None, None, -1) == 'ValueError: level must be >= 0'
assert error(builtins.__lazy_import__, 'a', globals()) == "SyntaxError: 'lazy import' is only allowed at module level"
assert error(builtins.__lazy_import__, '', globals()) == 'ValueError: Empty module name'
assert error(builtins.__lazy_import__, 'x', globals(), None, None, 1) == 'ImportError: attempted relative import with no known parent package'
p1 = __lazy_import__('lz_pkg.sub')
p2 = __lazy_import__('lz_pkg', fromlist='A')
p3 = __lazy_import__(name='lz_a', globals=globals(), locals=None, fromlist=(), level=0)
assert (repr(globals()['p1']), repr(globals()['p2']), repr(globals()['p3'])) == ("<lazy_import 'lz_pkg.sub'>", "<lazy_import 'lz_pkg...'>", "<lazy_import 'lz_a'>")
try:
    __lazy_import__('lz_pkg', globals(), None, ('A', 1))
except TypeError as e:
    assert str(e) == "Item in ``from list'' must be str, not int"
try:
    __lazy_import__('lz_pkg', globals(), None, 5)
except TypeError as e:
    assert str(e) == 'lazy_import: fromlist must be None, a string, or a tuple'
"#;

const MODULE_ATTRIBUTES: &str = r"import sys, builtins
builtins.LOG = []
sys.path.insert(0, root)
import lz_getattr
assert lz_getattr.anything == 'dyn:anything'
assert builtins.LOG == []
assert type(vars(lz_getattr)['lz_a']).__name__ == 'lazy_import'
assert lz_getattr.lz_a.X == 1 and builtins.LOG == ['lz_a']
assert type(vars(lz_getattr)['lz_a']).__name__ == 'module'
assert hasattr(lz_getattr, 'm') and builtins.LOG == ['lz_a', 'lz_pkg', 'lz_pkg.m']
from lz_getattr import m as m2
assert m2.C == 3
assert 'lz_a' in dir(lz_getattr)
import lz_star
assert type(vars(lz_star)['lz_b']).__name__ == 'lazy_import'
from lz_star import lz_b
assert lz_b.f() == 2 and type(vars(lz_star)['lz_b']).__name__ == 'module'
";

const STRESS: &str = r"import sys, builtins
builtins.LOG = []
sys.path.insert(0, root)
lazy import lz_pkg.sub
lazy from lz_pkg import m, A
lazy import lz_b as b
total = 0
for i in range(30):
    total += m.C + A + b.f() + lz_pkg.sub.B
    garbage = [object() for _ in range(20)]
assert total == 30 * 8
assert builtins.LOG == ['lz_pkg', 'lz_pkg.m', 'lz_b', 'lz_pkg.sub'], builtins.LOG
assert not [n for n in sys.lazy_modules if n.startswith('lz_')]
";

const SURFACE: &str = r#"import sys, _imp
assert not hasattr(sys, '_clear_type_descriptors')
for name in ('abi_info', 'get_lazy_imports', 'set_lazy_imports', 'get_lazy_imports_filter', 'set_lazy_imports_filter', 'lazy_modules'):
    assert hasattr(sys, name), name
assert repr(sys.abi_info) == "namespace(pointer_bits=64, free_threaded=False, debug=False, byteorder='little')"
assert type(sys.abi_info).__name__ == 'SimpleNamespace'
assert sys.flags.lazy_imports == -1 and len(sys.flags) == 18
assert sys.flags.n_fields == 22 and sys.flags.n_sequence_fields == 18
assert 'lazy_imports=' not in repr(sys.flags)
assert sys.set_lazy_imports.__text_signature__ == '($module, /, mode)'
assert sys.get_lazy_imports_filter.__text_signature__ == '($module, /)'
assert '_math_integer' in sys.stdlib_module_names and 'profiling' in sys.stdlib_module_names
assert 'sre_parse' not in sys.stdlib_module_names
assert _imp.pyc_magic_number_token == 168627794
assert _imp._set_lazy_attributes.__text_signature__ == '($module, modobj, name, /)'
assert _imp._set_lazy_attributes.__doc__ == 'Remove the resolved module name from sys.lazy_modules.'
sys.lazy_modules.add('lz_fake')
assert _imp._set_lazy_attributes(None, 'lz_fake') is None
assert 'lz_fake' not in sys.lazy_modules
try:
    _imp._set_lazy_attributes(None, 1)
except TypeError as e:
    assert str(e) == '_set_lazy_attributes() argument 2 must be str, not int', str(e)
import builtins
assert builtins.__lazy_import__.__text_signature__ == '($module, /, name, globals=None, locals=None,\n                fromlist=(), level=0)'
import json
assert not hasattr(json, '__cached__')
"#;

#[test]
fn placeholder_binding_and_reification_points() {
    run(BINDING, false);
}

#[test]
fn dotted_and_from_imports_track_lazy_modules() {
    run(PACKAGES, false);
}

#[test]
fn resolution_errors_cycles_and_import_hooks() {
    run(ERRORS, false);
}

#[test]
fn lazy_modules_attribute_filter_mode_all_and_lazy_import_builtin() {
    run(MODES, false);
}

#[test]
fn module_attribute_access_reifies_and_module_getattr_still_applies() {
    run(MODULE_ATTRIBUTES, false);
}

#[test]
fn small_lazy_program_under_gc_stress() {
    run(STRESS, true);
}

#[test]
fn sys_and_imp_surface_of_3_15() {
    run(SURFACE, false);
}
