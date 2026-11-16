//! POSIX, errno and `_stat` expectations established with CPython 3.14.6 on Darwin.
//!
//! Budget by design: four interpreters on Match: three broad cases without GC stress,
//! one native-only rooting case with stress (about 25 explicit POSIX operations).
//! No driver/step-reenter matrix and no pure-Python stdlib imports under stress.

mod support;

use abi::Value;
use objects::{Gc, dict, intern, string};
use std::sync::atomic::{AtomicU64, Ordering};
use vm::{VmThread, call, function};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct Directory(std::path::PathBuf);

impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "x2-posix-{}-{}",
            std::process::id(),
            NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).expect("create test directory");
        Self(path)
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

enum Collection {
    Normal,
    Stress,
}

fn interpreter(collection: Collection) -> Box<VmThread> {
    let mut config = support::config(vm::Driver::Match, false, false);
    config.gc_stress = matches!(collection, Collection::Stress);
    let mut vm = support::start(config);
    builtins::install(&mut vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(&mut vm)));
    vm::import::register_native(&mut vm, "posix", builtins::stdlib::posix::init);
    vm::import::register_native(&mut vm, "errno", builtins::stdlib::errno::init);
    vm::import::register_native(&mut vm, "_stat", builtins::stdlib::stat::init);
    vm
}

fn run(vm: &mut VmThread, source: &str, directory: Option<&Directory>) {
    let unit = support::compile(vm, source, "<posix test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<dict::Dict>::exact(globals).expect("dict");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("key");
    let name = intern::intern_static(&mut vm.rt, "__main__").expect("name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("name");
    if let Some(directory) = directory {
        let key = intern::intern_static(&mut vm.rt, "root").expect("key");
        let path = string::from_str(&mut vm.rt, directory.0.to_str().expect("UTF-8 temp path"))
            .expect("path");
        dict::setitem(&mut vm.rt, namespace, key, path).expect("root");
    }
    let function = function::new(vm, code, globals, vm.builtins()).expect("function");
    let _: Value = call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn filesystem_descriptors_and_directory_entries() {
    let directory = Directory::new();
    let mut vm = interpreter(Collection::Normal);
    run(
        &mut vm,
        r"
import posix as p
import errno
file = root + '/data'
fd = p.open(file, p.O_CREAT | p.O_EXCL | p.O_RDWR, 0o600)
try:
    assert p.get_inheritable(fd) is False
    assert p.get_blocking(fd) is True
    p.set_inheritable(fd, True)
    assert p.get_inheritable(fd) is True
    p.set_inheritable(fd, False)
    assert p.write(fd, b'hello') == 5
    assert p.write(fd, bytearray(b'!')) == 1
    assert p.lseek(fd, 0, 0) == 0
    assert p.read(fd, 20) == b'hello!'
    assert p.read(fd, 0) == b''
    assert p.fstat(fd=fd).st_size == 6
    p.ftruncate(fd, 3)
    p.chmod(fd, 0o600, follow_symlinks=False)
    p.fchmod(fd=fd, mode=0o600)
    p.fsync(fd=fd)
    assert p.stat(fd).st_size == 3
    copy = p.dup(fd)
    assert p.get_inheritable(copy) is False
    p.close(fd=copy)
finally:
    p.close(fd)
p.utime(file, ns=(1000000001, 2000000002))
s = p.stat(file)
assert isinstance(s, tuple)
assert len(s) == 10
assert s.st_atime_ns == 1000000001
assert s.st_mtime_ns == 2000000002
assert s[7] == 1 and s[8] == 2
assert s.st_atime == 1.000000001
assert s.st_mtime == 2.000000002
assert s.st_size == s[6] == 3
assert s.st_blksize > 0
assert s.st_blocks >= 0
if p.uname().sysname == 'Darwin':
    assert s.st_birthtime > 0 and s.n_fields == 22
else:
    assert not hasattr(s, 'st_birthtime') and s.n_fields == 19
assert s.n_sequence_fields == 10 and s.n_unnamed_fields == 3
p.symlink('data', root + '/alias')
assert p.readlink(root + '/alias') == 'data'
assert p.readlink((root + '/alias').encode()) == b'data'
assert p.lstat(root + '/alias').st_mode & 0o170000 == 0o120000
with p.scandir(root) as scanner:
    entries = {e.name: e for e in scanner}
assert sorted(entries) == ['alias', 'data']
entry = entries['data']
assert entry.path == file
assert entry.__fspath__() == file
assert entry.is_file() and not entry.is_dir() and not entry.is_symlink()
assert entry.inode() == s.st_ino
assert entry.stat() is entry.stat()
assert entry.stat(follow_symlinks=False) is entry.stat()
assert entries['alias'].is_symlink()
assert entries['alias'].is_file()
assert not entries['alias'].is_file(follow_symlinks=False)
assert sorted(p.listdir(root)) == ['alias', 'data']
assert sorted(p.listdir(root.encode())) == [b'alias', b'data']
scanner = p.scandir(root)
scanner.close()
scanner.close()
assert list(scanner) == []
directory_fd = p.open(root, p.O_RDONLY)
try:
    assert p.stat('data', dir_fd=directory_fd).st_size == 3
    assert sorted(p.listdir(directory_fd)) == ['alias', 'data']
    with p.scandir(directory_fd) as scanner:
        entries = {e.name: e for e in scanner}
    assert entries['data'].path == 'data'
    assert entries['data'].stat().st_size == 3
finally:
    p.close(directory_fd)
p.link(file, root + '/hard')
assert p.stat(root + '/hard').st_ino == s.st_ino
p.rename(root + '/hard', root + '/renamed')
p.replace(root + '/renamed', root + '/replaced')
p.unlink(root + '/replaced')
p.mkdir(root + '/directory', 0o700)
assert p.access(root + '/directory', p.F_OK)
p.rmdir(root + '/directory')
assert not p.access(root + '/directory', p.F_OK)
p.remove(root + '/alias')
p.unlink(file)
try:
    p.stat(file)
except FileNotFoundError as error:
    assert error.errno == errno.ENOENT
    assert error.filename == file
    assert error.filename2 is None
else:
    raise AssertionError('missing file did not fail')
try:
    p.rename(root + '/absent', root + '/destination')
except FileNotFoundError as error:
    assert error.filename == root + '/absent'
    assert error.filename2 == root + '/destination'
else:
    raise AssertionError('missing source did not fail')
read_fd, write_fd = p.pipe()
try:
    assert not p.get_inheritable(read_fd) and not p.get_inheritable(write_fd)
    p.set_blocking(read_fd, False)
    assert p.get_blocking(read_fd) is False
    try:
        p.read(read_fd, 1)
    except BlockingIOError as error:
        assert error.errno == errno.EAGAIN
    else:
        raise AssertionError('empty nonblocking pipe did not fail')
    assert p.write(write_fd, b'x') == 1
    assert p.read(read_fd, 1) == b'x'
finally:
    p.close(read_fd)
    p.close(write_fd)
",
        Some(&directory),
    );
    run(
        &mut vm,
        r"
import sys
import posix as p
events = []
denied = root + '/denied'
def hook(event, args):
    if event.startswith('os.'):
        events.append((event, args))
    if event == 'os.mkdir' and args[0] == denied:
        raise PermissionError('denied by mkdir audit hook')
sys.addaudithook(hook)
path = root + '/audited'
renamed = root + '/renamed'
p.mkdir(path, 0o700)
p.rename(path, renamed)
p.rmdir(renamed)
assert events == [('os.mkdir', (path, 0o700, -1)), ('os.rename', (path, renamed, -1, -1)), ('os.rmdir', (renamed, -1))], 'filesystem audit tuples: actual=' + repr(events)
events.clear()
assert p.listdir(root) == [], 'audited listdir: actual=' + repr(events)
with p.scandir(root) as scanner:
    assert list(scanner) == [], 'audited scandir: actual=' + repr(events)
assert events == [('os.listdir', (root,)), ('os.scandir', (root,))], 'enumeration audit tuples: actual=' + repr(events)
events.clear()
p.putenv('X2_NATIVE_AUDIT_TEST', 'value')
p.unsetenv('X2_NATIVE_AUDIT_TEST')
assert events == [('os.putenv', (b'X2_NATIVE_AUDIT_TEST', b'value')), ('os.unsetenv', (b'X2_NATIVE_AUDIT_TEST',))], 'environment audit tuples: actual=' + repr(events)
events.clear()
try:
    p.unsetenv('X2_NATIVE_BAD=name')
except OSError as error:
    assert error.errno == 22, 'invalid unsetenv: actual=' + repr(error)
else:
    raise AssertionError('invalid unsetenv: expected OSError')
assert events == [('os.unsetenv', (b'X2_NATIVE_BAD=name',))], 'invalid unsetenv audit: actual=' + repr(events)
try:
    p.mkdir(denied)
except PermissionError as error:
    assert str(error) == 'denied by mkdir audit hook', 'audit denial: actual=' + repr(error)
else:
    raise AssertionError('mkdir audit denial: expected PermissionError')
assert not p.access(denied, p.F_OK), 'denied mkdir changed the filesystem: actual=' + repr(denied)
",
        Some(&directory),
    );
}

#[test]
fn protocols_records_constants_and_errors() {
    let mut vm = interpreter(Collection::Normal);
    run(
        &mut vm,
        r#"
import posix as p
import errno
import _stat as s
assert p.error is OSError
assert not hasattr(p, 'SEEK_SET') and not hasattr(p, 'SEEK_CUR') and not hasattr(p, 'SEEK_END')
assert (p.SEEK_DATA, p.SEEK_HOLE) == ((4, 3) if p.uname().sysname == 'Darwin' else (3, 4))
assert all(isinstance(k, bytes) and isinstance(v, bytes) for k, v in p.environ.items())
class Path:
    def __fspath__(self):
        return b'hello'
assert p.fspath(Path()) == b'hello'
class MissingDescriptor:
    def __get__(self, instance, owner):
        return None
class DescriptorPath:
    __fspath__ = MissingDescriptor()
try:
    p.fspath(DescriptorPath())
except TypeError as error:
    assert str(error) == 'expected str, bytes or os.PathLike object, not DescriptorPath'
else:
    raise AssertionError('None-valued special descriptor accepted')
class Wrong:
    def __fspath__(self):
        return 3
for value, message in [(3, 'expected str, bytes or os.PathLike object, not int'),
                       (Wrong(), 'expected Wrong.__fspath__() to return str or bytes, not int')]:
    try:
        p.fspath(value)
    except TypeError as error:
        assert str(error) == message
    else:
        raise AssertionError('bad path accepted')
try:
    p.stat(1.5)
except TypeError as error:
    assert str(error) == 'stat: path should be string, bytes, os.PathLike or integer, not float'
else:
    raise AssertionError('invalid stat path accepted')
try:
    p.open(1, 0)
except TypeError as error:
    assert str(error) == 'open: path should be string, bytes or os.PathLike, not int'
else:
    raise AssertionError('invalid open path accepted')
try:
    p.stat('.')
    p.stat('.', unknown=True)
except TypeError as error:
    assert str(error) == "stat() got an unexpected keyword argument 'unknown'"
else:
    raise AssertionError('unknown stat keyword accepted')
assert repr(p.terminal_size((80, 24))) == 'os.terminal_size(columns=80, lines=24)'
assert p.terminal_size((80, 24)).columns == 80
assert p.terminal_size((80, 24))[1] == 24
stat = p.stat_result(range(10))
assert isinstance(stat, tuple) and len(stat) == 10
assert stat.st_atime == 7 and stat.st_mtime == 8 and stat.st_ctime == 9
assert stat.st_atime_ns is None
if p.uname().sysname == 'Darwin':
    assert stat.st_birthtime is None
else:
    assert not hasattr(stat, 'st_birthtime')
assert repr(stat) == 'os.stat_result(st_mode=0, st_ino=1, st_dev=2, st_nlink=3, st_uid=4, st_gid=5, st_size=6, st_atime=7, st_mtime=8, st_ctime=9)'
assert p.uname().sysname in ('Darwin', 'Linux')
assert len(p.uname()) == 5
assert p.times().elapsed > 0
assert len(p.urandom(17)) == 17
assert p.urandom(0) == b''
assert p.cpu_count() is None or p.cpu_count() > 0
assert p.getpid() > 0 and p.getppid() > 0
assert p.getuid() >= 0 and p.geteuid() >= 0 and p.getgid() >= 0 and p.getegid() >= 0
assert p.sysconf('SC_CLK_TCK') == p.sysconf(p.sysconf_names['SC_CLK_TCK'])
assert p.waitstatus_to_exitcode(status=0) == 0
assert p.waitstatus_to_exitcode(3 << 8) == 3
assert p.waitstatus_to_exitcode(9) == -9
try:
    p.waitstatus_to_exitcode(127)
except ValueError as error:
    assert str(error) == 'process stopped by delivery of signal 0'
assert p.WIFEXITED(0) and p.WEXITSTATUS(3 << 8) == 3
assert p.WIFSIGNALED(9) and p.WTERMSIG(9) == 9
assert errno.ENOENT == 2
assert errno.EAGAIN == errno.EWOULDBLOCK == (35 if p.uname().sysname == 'Darwin' else 11)
assert errno.errorcode[errno.ENOENT] == 'ENOENT'
assert errno.errorcode[errno.EAGAIN] == 'EAGAIN'
assert s.S_IFMT(0o100755) == s.S_IFREG
assert s.S_IMODE(0o104755) == 0o4755
assert s.S_ISDIR(0o040755) and s.S_ISREG(0o100644)
assert s.S_ISLNK(0o120777)
assert s.S_ISWHT(0o160000) == (p.uname().sysname == 'Darwin')
assert not s.S_ISDOOR(0) and not s.S_ISPORT(0)
assert s.filemode(0o104755) == '-rwsr-xr-x'
assert s.filemode(0o160777) == ('wrwxrwxrwx' if p.uname().sysname == 'Darwin' else '?rwxrwxrwx')
try:
    s.S_IFMT(-1)
except OverflowError as error:
    assert str(error) == "can't convert negative value to unsigned int"
else:
    raise AssertionError('negative unsigned mode accepted')
try:
    p.register_at_fork(before=None)
except TypeError as error:
    assert str(error) == "'before' must be callable, not NoneType"
else:
    raise AssertionError('non-callable at-fork hook accepted')
try:
    p.execve(path='/not-real-x2', argv=['x'], env={})
except FileNotFoundError as error:
    assert error.filename == '/not-real-x2'
else:
    raise AssertionError('nonexistent execve path accepted')
pid = p.posix_spawn('/bin/sh', ['sh', '-c', 'exit 7'], {})
waited, status = p.waitpid(pid, 0)
assert waited == pid and p.waitstatus_to_exitcode(status) == 7
if p.uname().sysname == 'Darwin':
    assert not hasattr(p, 'sched_param')
    try:
        p.posix_spawn('/not-real-x2', ['x'], {}, scheduler=(None, None))
    except NotImplementedError as error:
        assert str(error) == 'The scheduler option is not supported in this system.'
    else:
        raise AssertionError('unsupported scheduler option accepted')
else:
    assert not hasattr(p, 'lchmod')
    parameter = p.sched_param(sched_priority=0)
    assert parameter.sched_priority == parameter[0] == 0
    child = p.posix_spawn('/bin/sh', ['sh', '-c', 'exit 0'], {},
                          scheduler=(p.SCHED_OTHER, parameter), setsid=True,
                          setsigmask=(64,), file_actions=[(p.POSIX_SPAWN_CLOSEFROM, 3)])
    assert p.waitstatus_to_exitcode(p.waitpid(child, 0)[1]) == 0
    try:
        p.execve(path=-2, argv=['x'], env={})
    except OSError as error:
        assert error.errno == errno.EBADF and error.filename == -2
    else:
        raise AssertionError('invalid fd execve succeeded')
"#,
        None,
    );
}

#[test]
fn unchanged_os_posixpath_genericpath_and_stat_import_and_roundtrip_bytes() {
    let directory = Directory::new();
    let mut vm = interpreter(Collection::Normal);
    run(
        &mut vm,
        r"
import os
import posixpath
import genericpath
import stat
assert os.name == 'posix'
assert os.path is posixpath
assert os.fsencode(os.fsdecode(b'\xff')) == b'\xff'
assert os.path.basename('/a/b') == 'b'
assert os.path.join('/a', 'b') == '/a/b'
assert os.path.isdir(root)
assert genericpath.exists(root)
assert stat.S_ISDIR(os.stat(root).st_mode)
component = '名'.encode('utf-8')
name = os.fsencode(root) + b'/' + component
fd = os.open(name, os.O_CREAT | os.O_WRONLY, 0o600)
os.close(fd)
assert component in os.listdir(os.fsencode(root))
assert '名' in os.listdir(root)
os.unlink(name)
key = 'X2_POSIX_TEST_ENVIRONMENT'
os.environ[key] = 'roundtrip'
assert os.environb[key.encode()] == b'roundtrip'
assert os.getenv(key) == 'roundtrip'
del os.environ[key]
assert key not in os.environ
assert isinstance(os.getcwd(), str) and isinstance(os.getcwdb(), bytes)
",
        Some(&directory),
    );
    #[cfg(target_os = "linux")]
    run(
        &mut vm,
        r"
import os
name = os.fsencode(root) + b'/\xff'
fd = os.open(name, os.O_CREAT | os.O_WRONLY, 0o600)
os.close(fd)
assert b'\xff' in os.listdir(os.fsencode(root))
assert os.fsdecode(b'\xff') in os.listdir(root)
os.unlink(name)
",
        Some(&directory),
    );
}

#[test]
fn native_paths_stat_and_scandir_keep_values_rooted() {
    let directory = Directory::new();
    let mut vm = interpreter(Collection::Stress);
    run(
        &mut vm,
        r"
import posix as p
class Path:
    def __fspath__(self):
        return root + '/rooted'
source = Path()
fd = p.open(source, p.O_CREAT | p.O_RDWR, 0o600)
try:
    assert p.write(fd, b'rooted') == 6
    assert p.lseek(fd, 0, 0) == 0
    assert p.read(fd, 6) == b'rooted'
    assert p.fstat(fd=fd).st_size == 6
finally:
    p.close(fd)
scanner = p.scandir(root)
entry = next(scanner)
cached = entry.stat()
assert p.listdir(root) == ['rooted']
assert p.stat(source).st_ino == cached.st_ino
assert entry.name == 'rooted'
assert entry.stat() is cached
assert entry.__fspath__() == root + '/rooted'
scanner.close()
p.unlink(source)
assert p.listdir(root) == []
",
        Some(&directory),
    );
}
