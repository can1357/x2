//! The `tempfile` port against its source.
//!
//! One program records the module's surface (names in order, kinds, `__all__`, docstring,
//! the members' line numbers, the `_RandomNameSequence` class), the values the module body
//! computes (open flags, `_rmtree_use_dir_fd`, `_nofollow_mode`, `_O_TMPFILE_WORKS`) and
//! behavior (the name sequence and its generator, `mkstemp`, `mkdtemp`, `mktemp`, the four file
//! and directory classes, `_Random` read and replaced). It runs once with the port and once
//! with `-X native_stdlib=off`; the records must be equal. The port's implementation import
//! (`_Random`) and its two hooks are left out of the name list, as the plan accepts.
//!
//! Budget: two Match interpreters, normal GC.

mod support;

use objects::list::List;
use objects::{Gc, dict, intern, string};
use vm::import::{NativeStdlib, set_native_stdlib};
use vm::{call, function};

const REPORT: &str = r#"
import sys, os, inspect, warnings, gc
import tempfile

out = []
def note(*parts):
    out.append(' | '.join(str(p) for p in parts))

def attempt(label, function):
    try:
        note(label, 'ok', repr(function()))
    except BaseException as error:
        note(label, 'raised', type(error).__name__, str(error))

hidden = {'_Random', '__getattr__', '__dir__'}
note('names', [name for name in vars(tempfile) if name not in hidden and (not name.startswith('__') or name == '__all__')])
note('all', tempfile.__all__)
note('doc', repr(tempfile.__doc__))
for name, value in vars(tempfile).items():
    if name.startswith('__') or name in hidden:
        continue
    kind = type(value).__name__
    shown = value.__name__ if kind == 'module' else value.__qualname__ if hasattr(value, '__qualname__') else repr(value) if not hasattr(value, 'acquire') else 'lock'
    note('name', name, kind, shown)
    code = getattr(value, '__code__', None)
    if code is not None:
        note('code', name, code.co_firstlineno, code.co_qualname, code.co_filename == tempfile.__file__)
    if isinstance(value, type):
        note('class', name, value.__module__, value.__qualname__, [base.__qualname__ for base in value.__mro__],
             list(vars(value)), repr(value.__doc__), value.__firstlineno__, value.__static_attributes__)
note('dir', [name for name in dir(tempfile) if name not in hidden])
note('source', inspect.getsource(tempfile.TemporaryFile).splitlines()[0], inspect.getsource(tempfile.mkstemp).splitlines()[0])

sequence = tempfile._RandomNameSequence()
note('sequence', iter(sequence) is sequence, type(sequence.rng).__name__, sequence.rng is sequence.rng,
     sequence._rng_pid == os.getpid(), sorted(vars(sequence)))
names = [next(sequence) for _ in range(20)]
note('names drawn', all(len(name) == 8 and set(name) <= set(sequence.characters) for name in names),
     len(set(names)) > 15)
note('random', tempfile._Random.__module__, tempfile._Random.__qualname__, 'random' in sys.modules)
class Fixed:
    def choices(self, population, k):
        return ['x'] * k
class Stub:
    def __init__(self):
        self.made = True
    choices = Fixed.choices
original_random = tempfile._Random
tempfile._Random = Stub
fresh = tempfile._RandomNameSequence()
note('replaced', next(fresh), type(fresh.rng).__name__)
fresh._rng_pid = -1
note('after fork', type(fresh.rng).__name__, fresh._rng_pid == os.getpid())
class Sub(tempfile._RandomNameSequence):
    characters = 'ab'
note('subclass', all(set(next(Sub())) <= {'x'} for _ in range(3)))
tempfile._Random = original_random

root = os.path.abspath('tempfile-port-report-%d' % os.getpid())
os.mkdir(root)
tempfile.tempdir = root
note('gettempdir', tempfile.gettempdir() == root, tempfile.gettempdirb() == os.fsencode(root), tempfile.gettempprefix())
fd, path = tempfile.mkstemp(suffix='.s', prefix='p-')
os.close(fd)
note('mkstemp', os.path.dirname(path) == root, os.path.basename(path).startswith('p-'), path.endswith('.s'))
note('mkdtemp', os.path.isdir(tempfile.mkdtemp(dir=root)))
note('mkdtemp bytes', type(tempfile.mkdtemp(dir=os.fsencode(root))).__name__)
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter('always')
    note('mktemp', tempfile.mktemp(dir=root).startswith(root), [w.category.__name__ for w in caught])
with tempfile.NamedTemporaryFile('w+', delete=True) as handle:
    handle.write('hello')
    handle.seek(0)
    note('named', handle.read(), os.path.exists(handle.name), type(handle).__name__, handle.closed)
note('named closed', os.path.exists(handle.name))
with tempfile.TemporaryFile() as handle:
    handle.write(b'data')
    handle.seek(0)
    note('temporary', handle.read(), type(handle).__name__)
spooled = tempfile.SpooledTemporaryFile(max_size=4, mode='w+')
spooled.write('ab')
note('spooled', spooled._rolled, type(spooled._file).__name__)
spooled.write('cdef')
note('rolled', spooled._rolled, spooled.tell())
spooled.close()
note('alias', tempfile.SpooledTemporaryFile[int], tempfile.TemporaryDirectory[str])
with tempfile.TemporaryDirectory() as directory:
    os.mkdir(os.path.join(directory, 'inner'))
    note('directory', os.path.isdir(directory))
note('directory gone', os.path.exists(directory))
leftover = tempfile.TemporaryDirectory()
name = leftover.name
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter('always')
    del leftover
    gc.collect()
    note('implicit cleanup', os.path.exists(name), [w.category.__name__ for w in caught])
missing = os.path.join(root, 'missing')
try:
    tempfile.mkstemp(dir=missing)
except OSError as error:
    note('bad dir', type(error).__name__, error.errno, os.path.dirname(error.filename) == missing)
tempfile.tempdir = None
import shutil
shutil.rmtree(root)
note('flags', tempfile._text_openflags, tempfile._bin_openflags, tempfile._rmtree_use_dir_fd,
     tempfile._nofollow_mode, tempfile._O_TMPFILE_WORKS, tempfile.TMP_MAX, tempfile.template)

import builtins
builtins.PORT_REPORT = out
"#;

/// Runs `source` in a fresh interpreter whose ports follow `setting` and returns the lines it
/// leaves in `builtins.PORT_REPORT`.
fn report(setting: &NativeStdlib, source: &str) -> Vec<String> {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    set_native_stdlib(vm, setting).expect("switch");
    let unit = support::compile(vm, source, "<port report>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<dict::Dict>::exact(globals).expect("dict");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("key");
    let name = string::from_str(&mut vm.rt, "port_report").expect("name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("__name__");
    let builtins = vm.builtins();
    let function = function::new(vm, code, globals, builtins).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let builtins = Gc::<dict::Dict>::downcast(vm.builtins()).expect("the builtins namespace");
    let key = intern::intern_static(&mut vm.rt, "PORT_REPORT").expect("key");
    let lines = dict::lookup(&mut vm.rt, builtins, key).expect("lookup").expect("the report");
    let lines = Gc::<List>::exact(lines).expect("a list");
    (0..objects::list::len(lines))
        .map(|index| support::text(objects::list::item_at(lines, index).expect("in range")))
        .collect()
}

#[test]
fn the_port_reports_what_the_source_reports() {
    let source = report(&NativeStdlib::Off, REPORT);
    let ported = report(&NativeStdlib::On, REPORT);
    for (line, (expected, got)) in source.iter().zip(&ported).enumerate() {
        assert_eq!(got, expected, "record {line}");
    }
    assert_eq!(ported.len(), source.len());
}

/// Importing the port does not load `random` until a name is drawn; `_Random` is then bound
/// in the namespace, after the source's names.
#[test]
fn random_loads_on_first_use() {
    let lines = report(
        &NativeStdlib::On,
        "import sys, tempfile\nimport builtins\nout = ['random' in sys.modules, '_Random' in vars(tempfile), '_Random' in dir(tempfile)]\nnext(tempfile._RandomNameSequence())\nout += ['random' in sys.modules, list(vars(tempfile))[-1]]\nbuiltins.PORT_REPORT = [str(item) for item in out]\n",
    );
    assert_eq!(lines, ["False", "False", "True", "True", "_Random"]);
}
