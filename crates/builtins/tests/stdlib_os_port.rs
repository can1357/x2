//! The `stat`, `genericpath`, `posixpath` and `os` ports against their sources.
//!
//! One program records the four modules' surfaces (every name in namespace order with its
//! kind or value, the classes, `__all__`, docstrings), `os.path` and `sys.modules['os.path']`,
//! the `supports_*` sets, which conditional names exist, and behavior: `stat.filemode`, the
//! path functions on `str` and `bytes` with their errors, `os.environ`/`os.environb` reads,
//! writes and errors, `fsencode`/`fsdecode`/`fspath`/`PathLike`, `makedirs`, `walk`, `fwalk`,
//! `renames`, `removedirs`. It runs once with the ports and once with `-X native_stdlib=off`;
//! the records must be equal.
//!
//! Budget: two Match interpreters, normal GC; a scratch directory under /tmp, removed.

mod support;
#[path = "support/port_report.rs"]
mod port_report;

const REPORT: &str = r#"
import builtins, sys
# os first, as at a normal start (site): genericpath imported first is circular in the source too.
import os
import stat, genericpath, posixpath

out = []
def note(*parts):
    out.append(' | '.join(str(p) for p in parts))

def attempt(label, function):
    try:
        note(label, 'ok', repr(function()))
    except BaseException as error:
        note(label, 'raised', type(error).__name__, str(error))

def describe(value):
    kind = type(value).__name__
    if kind == 'builtin_function_or_method':
        return 'builtin'
    if isinstance(value, (int, str, bytes, float, type(None))):
        return kind + ' ' + repr(value)
    if kind == 'function':
        return 'function %s %s' % (value.__qualname__, value.__code__.co_firstlineno)
    return kind

def surface(module):
    note('doc', module.__name__, repr(module.__doc__))
    note('all', module.__name__, getattr(module, '__all__', None))
    for name, value in list(vars(module).items()):
        if name.startswith('__') and name.endswith('__') and name != '__all__':
            continue
        note('name', module.__name__, name, describe(value))
        if isinstance(value, type) and value.__module__ == module.__name__:
            note('class', name, value.__qualname__, type(value).__name__,
                 [base.__qualname__ for base in value.__mro__], list(vars(value)), repr(value.__doc__),
                 getattr(value, '__firstlineno__', None), sorted(getattr(value, '__abstractmethods__', ())))

for module in (stat, genericpath, posixpath, os):
    surface(module)

note('identities', sys.modules['os.path'] is os.path is posixpath, os.st is stat, os.abc.__name__,
     os.GenericAlias is type(list[int]), os.environ._data is os.environb._data,
     os.process_cpu_count is getattr(os, 'cpu_count', None), os.path.splitroot is sys.modules['posix']._path_splitroot_ex,
     os.path.normpath is sys.modules['posix']._path_normpath)
for name in ('supports_dir_fd', 'supports_fd', 'supports_follow_symlinks', 'supports_effective_ids'):
    note(name, sorted(f.__name__ for f in getattr(os, name)))
note('exists', [hasattr(os, n) for n in ('fwalk', 'spawnv', 'spawnl', 'spawnlp', 'popen', 'reload_environ',
                                        'add_dll_directory', '_wrap_close', '_check_bytes', '_fscodec',
                                        '_create_environ_mapping', '_names', '_have_functions', '_add')])

# stat
note('stat', stat.filemode(0o100644), stat.filemode(0o40755), stat.S_ISDIR(0o40000), stat.S_IMODE(0o104755),
     stat._filemode_table[0][:2], stat.SF_RESTRICTED, stat.FILE_ATTRIBUTE_HIDDEN, stat.ST_MTIME)

# genericpath and posixpath
note('commonprefix', genericpath.commonprefix(['/usr/lib', '/usr/local']), repr(posixpath.ALL_BUT_LAST),
     repr(posixpath.ALLOW_MISSING), posixpath.ALLOW_MISSING.__reduce__())
note('splitext', posixpath.splitext('a/b.tar.gz'), posixpath.splitext(b'x.y'), posixpath.splitext.__doc__)
note('join', posixpath.join('a', 'b', '/c', 'd'), posixpath.join(b'a', b'b'), posixpath.split('/a/b/'),
     posixpath.basename('/a/b'), posixpath.dirname('/a/b'), posixpath.isabs('/x'), posixpath.normcase('A'))
attempt('join mixed', lambda: posixpath.join('a', b'b'))
attempt('join int', lambda: posixpath.join('a', 3))
note('normpath', posixpath.normpath('a//b/../c/.'), posixpath.normpath(b'/..//x'), posixpath.splitroot('//a/b'),
     posixpath.splitdrive('/a'))
note('relpath', posixpath.relpath('/a/b/c', '/a/d'), posixpath.commonpath(['/a/b/c', '/a/b/d']))
attempt('commonpath empty', lambda: posixpath.commonpath([]))
note('expand', posixpath.expandvars('$NO_SUCH_VAR_X2/${NO_SUCH_VAR_X2}'), posixpath.expanduser('~nouser_x2/x'))
note('abspath', posixpath.abspath('x') == posixpath.join(os.getcwd(), 'x'), posixpath.realpath('/') ,
     posixpath.exists('/'), posixpath.isdir('/'), posixpath.isfile('/'), posixpath.islink('/'),
     posixpath.lexists('/no/such/x2'), posixpath.ismount('/'), posixpath.supports_unicode_filenames)
attempt('getsize missing', lambda: posixpath.getsize('/no/such/x2'))

# environ
key = 'X2_PORT_REPORT_VARIABLE'
os.environ[key] = 'value'
note('environ', os.environ[key], os.getenv(key), os.environb[key.encode()], key in os.environ,
     os.environ.get('X2_PORT_REPORT_MISSING', 'd'), os.getenvb(b'X2_PORT_REPORT_MISSING'),
     type(os.environ.copy()).__name__, repr(os.environ).startswith('environ({'),
     isinstance(os.environ, os.MutableMapping), os.environ.setdefault(key, 'other'))
del os.environ[key]
attempt('environ missing', lambda: os.environ[key])
attempt('environ bad key', lambda: os.environ.__setitem__(1, 'x'))
attempt('environb bad key', lambda: os.environb.__setitem__('x', b'x'))
note('environ or', type(os.environ | {}).__name__, type({} | os.environ).__name__)

# fs codec, fspath, PathLike
class P:
    def __fspath__(self):
        return '/p'
note('fs', os.fsencode('a\udcff'), os.fsdecode(b'a\xff'), os.fspath(P()), os.fsencode(P()),
     isinstance(P(), os.PathLike), issubclass(str, os.PathLike), os.PathLike[str], os._fspath(b'x'))
attempt('fspath int', lambda: os.fspath(3))
attempt('_fspath int', lambda: os._fspath(3))
attempt('fdopen bad', lambda: os.fdopen('x'))
attempt('popen bad', lambda: os.popen(3))
attempt('popen mode', lambda: os.popen('true', 'x'))
note('exec path', os.get_exec_path({'PATH': '/a:/b'}))

# makedirs, walk, fwalk, removedirs, renames
base = '/tmp/x2-port-report-%d' % os.getpid()
os.makedirs(os.path.join(base, 'a', 'b'), exist_ok=True)
with open(os.path.join(base, 'a', 'f.txt'), 'w') as f:
    f.write('x')
note('walk', sorted((os.path.relpath(top, base), sorted(dirs), sorted(files)) for top, dirs, files in os.walk(base)))
if hasattr(os, 'fwalk'):
    note('fwalk', sorted((os.path.relpath(top, base), sorted(dirs), sorted(files)) for top, dirs, files, fd in os.fwalk(base)))
attempt('makedirs exists', lambda: os.makedirs(os.path.join(base, 'a')))
os.renames(os.path.join(base, 'a', 'f.txt'), os.path.join(base, 'c', 'g.txt'))
note('renamed', sorted(os.listdir(base)))
os.remove(os.path.join(base, 'c', 'g.txt'))
os.removedirs(os.path.join(base, 'c'))
os.removedirs(os.path.join(base, 'a', 'b'))
note('removed', os.path.exists(base))


def fresh(name, blocked):
    """`name` imported anew while `sys.modules` blocks `blocked`, as `import_fresh_module` does."""
    saved = {n: sys.modules.pop(n, None) for n in [name] + blocked}
    try:
        for b in blocked:
            sys.modules[b] = None
        return __import__(name)
    finally:
        for n, m in saved.items():
            if m is None:
                sys.modules.pop(n, None)
            else:
                sys.modules[n] = m
py_stat = fresh('stat', ['_stat'])
note('blocked _stat', type(py_stat.S_ISDIR).__name__, py_stat.filemode(0o100644), py_stat.S_IFMT(0o40755), sorted(vars(py_stat))[:8])

builtins.PORT_REPORT = out
"#;

#[test]
fn the_ports_report_what_the_sources_report() {
    port_report::assert_ports_match_sources(REPORT);
}
