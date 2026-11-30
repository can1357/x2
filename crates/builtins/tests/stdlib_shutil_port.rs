//! The `shutil` port against its source.
//!
//! One program records the module's surface (names in order, kinds, `__all__`, docstring,
//! classes, the members' line numbers and source), the values the module body computes (the
//! compression flags, the archive and unpack format tables, `_use_fd_functions`,
//! `_rmtree_impl`, the platform variants) and behavior (copying, trees, `move`, `rmtree`,
//! archives, `which`, `disk_usage`, `ignore_patterns`, the deprecated `ExecError`). It runs
//! once with the port and once with `-X native_stdlib=off`; the records must be equal.
//!
//! Budget: two Match interpreters, normal GC.

mod support;

use objects::list::List;
use objects::{Gc, dict, intern, string};
use vm::import::{NativeStdlib, set_native_stdlib};
use vm::{call, function};

const REPORT: &str = r#"
import sys, os, inspect, warnings
import shutil

out = []
def note(*parts):
    out.append(' | '.join(str(p) for p in parts))

def attempt(label, function):
    try:
        note(label, 'ok', repr(function()))
    except BaseException as error:
        note(label, 'raised', type(error).__name__, str(error))

def describe(value):
    if callable(value) and hasattr(value, '__qualname__'):
        return f'<{type(value).__name__} {value.__qualname__}>'
    if isinstance(value, (list, tuple)):
        return type(value)(describe(item) for item in value)
    if isinstance(value, dict):
        return {key: describe(item) for key, item in value.items()}
    return value

note('names', [name for name in vars(shutil) if not name.startswith('__') or name in ('__all__', '__getattr__')])
note('all', shutil.__all__)
note('doc', repr(shutil.__doc__))
for name, value in vars(shutil).items():
    if name.startswith('__') and name != '__getattr__':
        continue
    note('name', name, type(value).__name__, describe(value) if not isinstance(value, type(sys)) else value.__name__)
    code = getattr(value, '__code__', None)
    if code is not None:
        note('code', name, code.co_firstlineno, code.co_qualname, code.co_filename == shutil.__file__)
    if isinstance(value, type):
        note('class', name, value.__module__, value.__qualname__, [base.__qualname__ for base in value.__mro__],
             list(vars(value)), repr(value.__doc__), getattr(value, '__firstlineno__', None))
note('source', inspect.getsource(shutil.copyfile).splitlines()[0], inspect.getsource(shutil.disk_usage).splitlines()[:2])
note('flags', shutil._ZLIB_SUPPORTED, shutil._BZ2_SUPPORTED, shutil._LZMA_SUPPORTED, shutil._ZSTD_SUPPORTED)
note('platform', shutil._WINDOWS, shutil.posix, shutil.nt, shutil._winapi, shutil.COPY_BUFSIZE,
     shutil._USE_CP_SENDFILE, shutil._USE_CP_COPY_FILE_RANGE, shutil._HAS_FCOPYFILE, shutil._WIN_DEFAULT_PATHEXT)
note('fd', shutil._use_fd_functions, shutil._rmtree_impl.__name__, shutil.rmtree.avoids_symlink_attacks,
     shutil._make_tarball.supports_root_dir, shutil._make_zipfile.supports_root_dir)
note('formats', describe(shutil._ARCHIVE_FORMATS), describe(shutil._UNPACK_FORMATS))
note('format lists', shutil.get_archive_formats(), shutil.get_unpack_formats())
note('usage', shutil._ntuple_diskusage.__name__, shutil._ntuple_diskusage._fields,
     [getattr(shutil._ntuple_diskusage, field).__doc__ for field in shutil._ntuple_diskusage._fields])
usage = shutil.disk_usage('.')
note('disk_usage', type(usage).__name__, usage.total >= usage.used >= 0)
note('variants', shutil._copyxattr.__qualname__, shutil._rmtree_islink.__qualname__,
     shutil._rmtree_islink(os.lstat('.')))

root = os.path.abspath('shutil-port-report-%d' % os.getpid())
attempt('setup', lambda: os.mkdir(root))
src = os.path.join(root, 'src')
os.mkdir(src)
os.mkdir(os.path.join(src, 'sub'))
for name, text in [('a.txt', 'alpha'), ('b.log', 'beta'), ('sub/c.txt', 'gamma')]:
    with open(os.path.join(src, name), 'w') as handle:
        handle.write(text)
note('copyfile', os.path.basename(shutil.copyfile(os.path.join(src, 'a.txt'), os.path.join(root, 'copy.txt'))))
attempt('same file', lambda: shutil.copyfile(os.path.join(src, 'a.txt'), os.path.join(src, 'a.txt')))
note('copy2', os.path.basename(shutil.copy2(os.path.join(src, 'a.txt'), root)))
attempt('copytree', lambda: os.path.basename(shutil.copytree(src, os.path.join(root, 'tree'),
                                                              ignore=shutil.ignore_patterns('*.log'))))
note('tree', sorted(os.listdir(os.path.join(root, 'tree'))), sorted(os.listdir(os.path.join(root, 'tree', 'sub'))))
note('ignore', sorted(shutil.ignore_patterns('*.txt', 'x*')('.', ['a.txt', 'b.log', 'xy'])))
note('move', os.path.basename(shutil.move(os.path.join(root, 'copy.txt'), os.path.join(root, 'moved.txt'))))
for name in ['tar', 'gztar', 'bztar', 'xztar', 'zstdtar', 'zip']:
    attempt('archive ' + name, lambda: os.path.basename(shutil.make_archive(os.path.join(root, 'arch-' + name), name, src)))
for name, suffix in [('gztar', '.tar.gz'), ('zip', '.zip')]:
    target = os.path.join(root, 'unpacked-' + name)
    attempt('unpack ' + name, lambda: shutil.unpack_archive(os.path.join(root, 'arch-' + name + suffix), target))
    note('unpacked ' + name, sorted(os.listdir(target)) if os.path.isdir(target) else None)
attempt('unknown format', lambda: shutil.make_archive(os.path.join(root, 'x'), 'rar', src))
attempt('register', lambda: shutil.register_archive_format('noop', lambda *a, **k: None, [], 'nothing'))
note('registered', [name for name, _ in shutil.get_archive_formats()])
shutil.unregister_archive_format('noop')
note('which', shutil.which('sh') is not None, shutil.which('no-such-program-x2'))
attempt('rmtree', lambda: shutil.rmtree(root))
note('gone', os.path.exists(root))
attempt('rmtree missing', lambda: shutil.rmtree(root))
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter('always')
    note('ExecError', shutil.ExecError, [w.category.__name__ for w in caught])
attempt('missing', lambda: shutil.Missing)
note('terminal', type(shutil.get_terminal_size()).__name__)

import builtins
builtins.PORT_REPORT = out
"#;

/// The report of a fresh interpreter whose ports follow `setting`.
fn report(setting: &NativeStdlib) -> Vec<String> {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    set_native_stdlib(vm, setting).expect("switch");
    let unit = support::compile(vm, REPORT, "<port report>");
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
    let source = report(&NativeStdlib::Off);
    let ported = report(&NativeStdlib::On);
    for (line, (expected, got)) in source.iter().zip(&ported).enumerate() {
        assert_eq!(got, expected, "record {line}");
    }
    assert_eq!(ported.len(), source.len());
}

/// Importing the port loads none of the compression modules the source imports only to set
/// its flags.
#[test]
fn the_port_leaves_the_compression_modules_unloaded() {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let unit = support::compile(
        vm,
        "import sys, shutil\nimport builtins\nbuiltins.PORT_REPORT = [str(sorted(m for m in ('bz2', 'lzma', 'compression', 'compression.zstd') if m in sys.modules)), str(shutil._BZ2_SUPPORTED)]\n",
        "<port report>",
    );
    let code = vm.load_code(&unit).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let builtins = vm.builtins();
    let function = function::new(vm, code, globals, builtins).expect("function");
    call::run_with_locals(vm, function, globals).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let builtins = Gc::<dict::Dict>::downcast(vm.builtins()).expect("the builtins namespace");
    let key = intern::intern_static(&mut vm.rt, "PORT_REPORT").expect("key");
    let lines = dict::lookup(&mut vm.rt, builtins, key).expect("lookup").expect("the report");
    let lines = Gc::<List>::exact(lines).expect("a list");
    let lines: Vec<String> = (0..objects::list::len(lines))
        .map(|index| support::text(objects::list::item_at(lines, index).expect("in range")))
        .collect();
    assert_eq!(lines, ["[]", "True"]);
}
