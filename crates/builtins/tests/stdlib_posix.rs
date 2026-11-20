//! POSIX, errno and `_stat` expectations established with CPython 3.15.2 on Darwin.
//!
//! Budget by design: five interpreters on Match: four broad cases without GC stress,
//! one native-only rooting case with stress (about 25 explicit POSIX operations).
//! No driver/step-reenter matrix and no pure-Python stdlib imports under stress.

mod support;

use abi::Value;
use objects::{Gc, dict, intern, string};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use vm::{VmThread, call, function};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

/// Held by every test that forks: `os.wait()` in one test would otherwise reap a child another
/// test is about to `waitpid` for (the tests share one process).
static CHILDREN: Mutex<()> = Mutex::new(());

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

fn interpreter(collection: Collection) -> Box<vm::Interpreter> {
    let mut config = support::config(vm::Driver::Match, false, false);
    config.gc_stress = matches!(collection, Collection::Stress);
    let mut interp = support::start(config);
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm::import::register_native(vm, "posix", builtins::stdlib::posix::init);
    vm::import::register_native(vm, "errno", builtins::stdlib::errno::init);
    vm::import::register_native(vm, "_stat", builtins::stdlib::stat::init);
    interp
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
    let mut interp = interpreter(Collection::Normal);
    let vm = interp.main_context_mut();
    run(
        vm,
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
        vm,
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
    let _children = CHILDREN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut interp = interpreter(Collection::Normal);
    let vm = interp.main_context_mut();
    run(
        vm,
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
for size in (1, 255, 256, 257, 70000, (1 << 20) + 3):
    first, second = p.urandom(size), p.urandom(size)
    assert type(first) is bytes and len(first) == len(second) == size
    assert size < 16 or first != second
assert len(set(p.urandom(4096))) > 200
try:
    p.urandom(-1)
except ValueError as error:
    assert str(error) == 'negative argument not allowed'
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
                          setsigmask=(64,),
                          # The oracle's glibc headers predate POSIX_SPAWN_CLOSEFROM.
                          file_actions=[(p.POSIX_SPAWN_CLOSEFROM, 3)] if hasattr(p, 'POSIX_SPAWN_CLOSEFROM') else [])
    assert p.waitstatus_to_exitcode(p.waitpid(child, 0)[1]) == 0
    try:
        p.execve(path=-2, argv=['x'], env={})
    except OSError as error:
        # glibc's fexecve rejects a negative descriptor itself (EINVAL).
        assert error.errno == errno.EINVAL and error.filename == -2
    else:
        raise AssertionError('invalid fd execve succeeded')
"#,
        None,
    );
}

#[test]
fn unchanged_os_posixpath_genericpath_and_stat_import_and_roundtrip_bytes() {
    let directory = Directory::new();
    let mut interp = interpreter(Collection::Normal);
    let vm = interp.main_context_mut();
    run(
        vm,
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
        vm,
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
    let mut interp = interpreter(Collection::Stress);
    let vm = interp.main_context_mut();
    run(
        vm,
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

/// Every name CPython 3.15.2 exports from `posix` on this platform, with the deterministic
/// behaviour, errors and arity messages of the functions added by the audit (oracle-derived).
#[test]
fn audited_process_io_metadata_terminal_and_path_services_match_cpython() {
    let _children = CHILDREN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let directory = Directory::new();
    let mut interp = interpreter(Collection::Normal);
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
import errno
import os
import posix as p
import resource
import stat
import sys
import time
darwin = sys.platform == 'darwin'

def error(call, *args, **kwargs):
    try:
        call(*args, **kwargs)
    except BaseException as e:
        return f'{type(e).__name__}: {e}'
    raise AssertionError((call, args))
names = ['abort', 'chown', 'chroot', 'closerange', 'confstr', 'confstr_names', 'ctermid', 'device_encoding', 'fchown', 'fpathconf', 'fstatvfs', 'getgrouplist', 'getgroups', 'getloadavg', 'getlogin', 'getpgid', 'getpriority', 'getsid', 'grantpt', 'initgroups', 'killpg', 'lchown', 'lockf', 'login_tty', 'major', 'makedev', 'minor', 'mkfifo', 'mknod', 'nice', 'pathconf', 'pathconf_names', 'posix_openpt', 'pread', 'preadv', 'ptsname', 'pwrite', 'pwritev', 'readinto', 'readv', 'sched_get_priority_max', 'sched_get_priority_min', 'sched_yield', 'sendfile', 'setegid', 'seteuid', 'setgid', 'setgroups', 'setpgid', 'setpgrp', 'setpriority', 'setregid', 'setreuid', 'setsid', 'setuid', 'statvfs', 'statvfs_result', 'sync', 'system', 'tcgetpgrp', 'tcsetpgrp', 'ttyname', 'unlockpt', 'wait', 'wait3', 'wait4', 'waitid', 'waitid_result', 'writev', '_inputhook', '_is_inputhook_installed', '_path_normpath', '_path_splitroot_ex']
if darwin:
    names += ['_fcopyfile', 'chflags', 'lchflags']
missing = [name for name in names if not hasattr(p, name)]
assert not missing, missing
if darwin:
    assert (got := sorted((f.__name__ for f in os.supports_dir_fd))) == ['access', 'chmod', 'chown', 'link', 'lstat', 'mkdir', 'mkfifo', 'mknod', 'open', 'readlink', 'rename', 'rmdir', 'stat', 'symlink', 'unlink', 'utime'], ("sorted(f.__name__ for f in os.supports_dir_fd) == ['access', 'chmod', 'chown', 'link', 'lstat', 'mkdir', 'mkfifo', 'mknod', 'open', 'readlink', 'rename', 'rmdir', 'stat', 'symlink', 'unlink', 'utime']", got)
    assert (got := sorted((f.__name__ for f in os.supports_fd))) == ['chdir', 'chmod', 'chown', 'listdir', 'pathconf', 'scandir', 'stat', 'statvfs', 'truncate', 'utime'], ("sorted(f.__name__ for f in os.supports_fd) == ['chdir', 'chmod', 'chown', 'listdir', 'pathconf', 'scandir', 'stat', 'statvfs', 'truncate', 'utime']", got)
    assert (got := sorted((f.__name__ for f in os.supports_follow_symlinks))) == ['access', 'chflags', 'chmod', 'chown', 'link', 'stat', 'utime'], ("sorted(f.__name__ for f in os.supports_follow_symlinks) == ['access', 'chflags', 'chmod', 'chown', 'link', 'stat', 'utime']", got)
assert p.getpgid(0) == p.getpgid(pid=0) == p.getpgrp(), 'p.getpgid(0) == p.getpgid(pid=0) == p.getpgrp()'
assert p.getsid(0) > 0, 'p.getsid(0) > 0'
assert (got := error(p.getpgid, 'x')) == "TypeError: 'str' object cannot be interpreted as an integer", ('error(p.getpgid, \'x\') == "TypeError: \'str\' object cannot be interpreted as an integer"', got)
assert (got := error(p.getpgid)) == "TypeError: getpgid() missing required argument 'pid' (pos 1)", ('error(p.getpgid) == "TypeError: getpgid() missing required argument \'pid\' (pos 1)"', got)
assert (got := error(p.killpg, 0)) == 'TypeError: killpg expected 2 arguments, got 1', ("error(p.killpg, 0) == 'TypeError: killpg expected 2 arguments, got 1'", got)
priority = p.getpriority(p.PRIO_PROCESS, 0)
assert (got := p.getpriority(which=p.PRIO_PROCESS, who=0)) == priority, ('p.getpriority(which=p.PRIO_PROCESS, who=0) == priority', got)
assert p.setpriority(p.PRIO_PROCESS, 0, priority) is None, 'p.setpriority(p.PRIO_PROCESS, 0, priority) is None'
assert (got := error(p.setpriority, 0, 0)) == "TypeError: setpriority() missing required argument 'priority' (pos 3)", ('error(p.setpriority, 0, 0) == "TypeError: setpriority() missing required argument \'priority\' (pos 3)"', got)
assert isinstance(p.nice(0), int), 'isinstance(p.nice(0), int)'
groups = p.getgroups()
assert type(groups) is list and all((isinstance(g, int) for g in groups)), 'type(groups) is list and all(isinstance(g, int) for g in groups)'
assert (got := p.getgrouplist('root', 0)[0]) == 0, ("p.getgrouplist('root', 0)[0] == 0", got)
assert (got := error(p.getgrouplist, 5, 5)) == 'TypeError: getgrouplist() argument 1 must be str, not int', ("error(p.getgrouplist, 5, 5) == 'TypeError: getgrouplist() argument 1 must be str, not int'", got)
assert (got := error(p.getgrouplist, 'root')) == 'TypeError: getgrouplist expected 2 arguments, got 1', ("error(p.getgrouplist, 'root') == 'TypeError: getgrouplist expected 2 arguments, got 1'", got)
assert (got := error(p.setgroups, 5)) == 'TypeError: setgroups argument must be a sequence', ("error(p.setgroups, 5) == 'TypeError: setgroups argument must be a sequence'", got)
assert (got := error(p.setgroups, ['a'])) == 'TypeError: groups must be integers', ("error(p.setgroups, ['a']) == 'TypeError: groups must be integers'", got)
assert p.setuid(p.getuid()) is None and p.setreuid(-1, -1) is None and (p.setregid(-1, -1) is None), 'p.setuid(p.getuid()) is None and p.setreuid(-1, -1) is None and p.setregid(-1, -1) is None'
assert (got := error(p.setuid, -5)) == 'OverflowError: uid is less than minimum', ("error(p.setuid, -5) == 'OverflowError: uid is less than minimum'", got)
assert (got := error(p.setuid, 'x')) == 'TypeError: uid should be integer, not str', ("error(p.setuid, 'x') == 'TypeError: uid should be integer, not str'", got)
assert p.sched_yield() is None, 'p.sched_yield() is None'
assert p.sched_get_priority_max(p.SCHED_OTHER) >= p.sched_get_priority_min(policy=p.SCHED_OTHER), 'p.sched_get_priority_max(p.SCHED_OTHER) >= p.sched_get_priority_min(policy=p.SCHED_OTHER)'
assert p.WEXITSTATUS(status=768) == 3 and p.WIFEXITED(status=768) is True, 'p.WEXITSTATUS(status=768) == 3 and p.WIFEXITED(status=768) is True'
assert (got := error(p.WEXITSTATUS)) == "TypeError: WEXITSTATUS() missing required argument 'status' (pos 1)", ('error(p.WEXITSTATUS) == "TypeError: WEXITSTATUS() missing required argument \'status\' (pos 1)"', got)
assert (got := error(p.register_at_fork)) == 'TypeError: At least one argument is required.', ("error(p.register_at_fork) == 'TypeError: At least one argument is required.'", got)
assert (got := error(p.register_at_fork, 1, 2, 3, 4)) == 'TypeError: register_at_fork() takes at most 3 arguments (4 given)', ("error(p.register_at_fork, 1, 2, 3, 4) == 'TypeError: register_at_fork() takes at most 3 arguments (4 given)'", got)
assert (got := error(p.register_at_fork, 1)) == 'TypeError: register_at_fork() takes no positional arguments', ("error(p.register_at_fork, 1) == 'TypeError: register_at_fork() takes no positional arguments'", got)
assert p.system(':') == 0 and p.system('exit 3') == 768 and (p.system(command=b'exit 2') == 512), "p.system(':') == 0 and p.system('exit 3') == 768 and p.system(command=b'exit 2') == 512"
assert (got := error(p.system, 5)) == 'TypeError: expected str, bytes or os.PathLike object, not int', ("error(p.system, 5) == 'TypeError: expected str, bytes or os.PathLike object, not int'", got)
loads = p.getloadavg()
assert type(loads) is tuple and len(loads) == 3 and all((type(x) is float for x in loads)), 'type(loads) is tuple and len(loads) == 3 and all(type(x) is float for x in loads)'
assert (got := p.ctermid()) == '/dev/tty', ("p.ctermid() == '/dev/tty'", got)
assert error(p.waitid, p.P_ALL, 0, p.WEXITED | p.WNOHANG).startswith('ChildProcessError: [Errno 10]'), "error(p.waitid, p.P_ALL, 0, p.WEXITED | p.WNOHANG).startswith('ChildProcessError: [Errno 10]')"
assert error(p.wait).startswith('ChildProcessError'), "error(p.wait).startswith('ChildProcessError')"
pid = os.fork()
if pid == 0:
    os._exit(7)
result = p.waitid(p.P_PID, pid, p.WEXITED)
assert type(result) is p.waitid_result and len(result) == 5, 'type(result) is p.waitid_result and len(result) == 5'
assert (got := (result.si_pid, result.si_status, result.si_code)) == (pid, 7, p.CLD_EXITED), ('(result.si_pid, result.si_status, result.si_code) == (pid, 7, p.CLD_EXITED)', got)
assert (got := repr(p.waitid_result((1, 2, 3, 4, 5)))) == 'posix.waitid_result(si_pid=1, si_uid=2, si_signo=3, si_status=4, si_code=5)', ("repr(p.waitid_result((1, 2, 3, 4, 5))) == 'posix.waitid_result(si_pid=1, si_uid=2, si_signo=3, si_status=4, si_code=5)'", got)
pid = os.fork()
if pid == 0:
    os._exit(4)
child, status, usage = p.wait4(pid, 0)
assert (child, status) == (pid, 4 << 8) and type(usage) is resource.struct_rusage, '(child, status) == (pid, 4 << 8) and type(usage) is resource.struct_rusage'
pid = os.fork()
if pid == 0:
    os._exit(5)
child, status, usage = p.wait3(options=0)
assert (child, status) == (pid, 5 << 8) and len(usage) == 16, '(child, status) == (pid, 5 << 8) and len(usage) == 16'
pid = os.fork()
if pid == 0:
    os._exit(6)
assert (got := p.wait()) == (pid, 6 << 8), ('p.wait() == (pid, 6 << 8)', got)
fd = p.open(root + '/io', p.O_CREAT | p.O_RDWR, 384)
assert (got := p.pwrite(fd, b'0123456789', 0)) == 10, ("p.pwrite(fd, b'0123456789', 0) == 10", got)
assert p.pread(fd, 4, 2) == b'2345' and p.pread(fd, 20, 0) == b'0123456789', "p.pread(fd, 4, 2) == b'2345' and p.pread(fd, 20, 0) == b'0123456789'"
assert (got := error(p.pread, fd, -1, 0)) == 'OSError: [Errno 22] Invalid argument', ("error(p.pread, fd, -1, 0) == 'OSError: [Errno 22] Invalid argument'", got)
assert (got := error(p.pread, fd, 1)) == 'TypeError: pread expected 3 arguments, got 2', ("error(p.pread, fd, 1) == 'TypeError: pread expected 3 arguments, got 2'", got)
assert (got := error(p.pwrite, fd, 'x', 0)) == "TypeError: a bytes-like object is required, not 'str'", ('error(p.pwrite, fd, \'x\', 0) == "TypeError: a bytes-like object is required, not \'str\'"', got)
first, second = (bytearray(3), bytearray(2))
assert (got := p.lseek(fd, 0, 0)) == 0, ('p.lseek(fd, 0, 0) == 0', got)
assert p.readv(fd, [first, second]) == 5 and (first, second) == (bytearray(b'012'), bytearray(b'34')), "p.readv(fd, [first, second]) == 5 and (first, second) == (bytearray(b'012'), bytearray(b'34'))"
assert (got := error(p.readv, fd, [b'xx'])) == 'BufferError: Object is not writable.', ("error(p.readv, fd, [b'xx']) == 'BufferError: Object is not writable.'", got)
assert (got := error(p.readv, fd, 5)) == 'TypeError: readv() arg 2 must be a sequence', ("error(p.readv, fd, 5) == 'TypeError: readv() arg 2 must be a sequence'", got)
if darwin:
    assert (got := error(p.readv, fd, [])) == 'OSError: [Errno 22] Invalid argument', ("error(p.readv, fd, []) == 'OSError: [Errno 22] Invalid argument'", got)
else:
    assert p.readv(fd, []) == 0  # Linux reads nothing into no buffers
assert (got := p.writev(fd, [b'a', bytearray(b'bc')])) == 3, ("p.writev(fd, [b'a', bytearray(b'bc')]) == 3", got)
assert (got := error(p.writev, fd, 5)) == 'TypeError: writev() arg 2 must be a sequence', ("error(p.writev, fd, 5) == 'TypeError: writev() arg 2 must be a sequence'", got)
assert (got := error(p.writev, fd, [5])) == "TypeError: a bytes-like object is required, not 'int'", ('error(p.writev, fd, [5]) == "TypeError: a bytes-like object is required, not \'int\'"', got)
assert (got := p.pread(fd, 10, 0)) == b'01234abc89', ("p.pread(fd, 10, 0) == b'01234abc89'", got)
assert (got := p.pwritev(fd, [b'Q', b'R'], 0)) == 2, ("p.pwritev(fd, [b'Q', b'R'], 0) == 2", got)
target = bytearray(4)
assert p.preadv(fd, [target], 0) == 4 and target == bytearray(b'QR23'), "p.preadv(fd, [target], 0) == 4 and target == bytearray(b'QR23')"
assert (got := error(p.preadv, fd, 5, 0)) == 'TypeError: preadv2() arg 2 must be a sequence', ("error(p.preadv, fd, 5, 0) == 'TypeError: preadv2() arg 2 must be a sequence'", got)
assert (got := error(p.pwritev, fd, 5, 0)) == 'TypeError: pwritev() arg 2 must be a sequence', ("error(p.pwritev, fd, 5, 0) == 'TypeError: pwritev() arg 2 must be a sequence'", got)
assert (got := p.lseek(fd, 8, 0)) == 8, ('p.lseek(fd, 8, 0) == 8', got)
buffer = bytearray(4)
assert p.readinto(fd, buffer) == 2 and buffer == bytearray(b'89\x00\x00'), "p.readinto(fd, buffer) == 2 and buffer == bytearray(b'89\\0\\0')"
assert (got := error(p.readinto, fd, b'xx')) == 'TypeError: readinto() argument 2 must be read-write bytes-like object, not bytes', ("error(p.readinto, fd, b'xx') == 'TypeError: readinto() argument 2 must be read-write bytes-like object, not bytes'", got)
assert (got := error(p.readinto, fd, None)) == 'TypeError: readinto() argument 2 must be read-write bytes-like object, not None', ("error(p.readinto, fd, None) == 'TypeError: readinto() argument 2 must be read-write bytes-like object, not None'", got)
assert p.lockf(fd, p.F_LOCK, 0) is None and p.lockf(fd, p.F_ULOCK, 0) is None, 'p.lockf(fd, p.F_LOCK, 0) is None and p.lockf(fd, p.F_ULOCK, 0) is None'
assert (got := error(p.lockf, fd, 1)) == 'TypeError: lockf expected 3 arguments, got 2', ("error(p.lockf, fd, 1) == 'TypeError: lockf expected 3 arguments, got 2'", got)
assert p.device_encoding(fd) is None and p.device_encoding(fd=fd) is None, 'p.device_encoding(fd) is None and p.device_encoding(fd=fd) is None'
read_end, write_end = p.pipe()
p.closerange(read_end, write_end + 1)
assert error(p.fstat, read_end).startswith('OSError: [Errno 9]'), "error(p.fstat, read_end).startswith('OSError: [Errno 9]')"
assert error(p.fstat, write_end).startswith('OSError: [Errno 9]'), "error(p.fstat, write_end).startswith('OSError: [Errno 9]')"
path = root + '/io'
assert p.chown(path, -1, -1) is None and p.fchown(fd, -1, -1) is None and (p.lchown(path, -1, -1) is None), 'p.chown(path, -1, -1) is None and p.fchown(fd, -1, -1) is None and p.lchown(path, -1, -1) is None'
assert p.chown(fd, -1, -1) is None, 'p.chown(fd, -1, -1) is None'
assert (got := error(p.chown, fd, -1, -1, dir_fd=3)) == "ValueError: chown: can't specify both dir_fd and fd", ('error(p.chown, fd, -1, -1, dir_fd=3) == "ValueError: chown: can\'t specify both dir_fd and fd"', got)
assert (got := error(p.chown, fd, -1, -1, follow_symlinks=False)) == 'ValueError: chown: cannot use fd and follow_symlinks together', ("error(p.chown, fd, -1, -1, follow_symlinks=False) == 'ValueError: chown: cannot use fd and follow_symlinks together'", got)
assert (got := error(p.chown, path, 'x', 1)) == 'TypeError: uid should be integer, not str', ("error(p.chown, path, 'x', 1) == 'TypeError: uid should be integer, not str'", got)
assert (got := error(p.chown, 1.5, -1, -1)) == 'TypeError: chown: path should be string, bytes, os.PathLike or integer, not float', ("error(p.chown, 1.5, -1, -1) == 'TypeError: chown: path should be string, bytes, os.PathLike or integer, not float'", got)
assert (got := error(p.chown, path)) == "TypeError: chown() missing required argument 'uid' (pos 2)", ('error(p.chown, path) == "TypeError: chown() missing required argument \'uid\' (pos 2)"', got)
assert (got := error(p.chown, root + '/missing', -1, -1)) == f"FileNotFoundError: [Errno 2] No such file or directory: '{root}/missing'", ('error(p.chown, root + \'/missing\', -1, -1) == f"FileNotFoundError: [Errno 2] No such file or directory: \'{root}/missing\'"', got)
fifo = root + '/fifo'
assert p.mkfifo(fifo, 384) is None and stat.S_ISFIFO(p.stat(fifo).st_mode), 'p.mkfifo(fifo, 0o600) is None and stat.S_ISFIFO(p.stat(fifo).st_mode)'
try:
    p.mkfifo(fifo)
except FileExistsError as e:
    assert e.filename is None and e.errno == errno.EEXIST, 'e.filename is None and e.errno == errno.EEXIST'
else:
    raise AssertionError('mkfifo over an existing file')
p.unlink(fifo)
assert p.major(p.makedev(3, 7)) == 3 and p.minor(p.makedev(3, 7)) == 7, 'p.major(p.makedev(3, 7)) == 3 and p.minor(p.makedev(3, 7)) == 7'
assert (got := error(p.minor, 'x')) == "TypeError: 'str' object cannot be interpreted as an integer", ('error(p.minor, \'x\') == "TypeError: \'str\' object cannot be interpreted as an integer"', got)
assert (got := error(p.major, -2)) == "OverflowError: can't convert negative int to unsigned", ('error(p.major, -2) == "OverflowError: can\'t convert negative int to unsigned"', got)
assert (got := error(p.major, 2 ** 70)) == 'OverflowError: int too big to convert', ("error(p.major, 2**70) == 'OverflowError: int too big to convert'", got)
assert (got := error(p.makedev, 1)) == 'TypeError: makedev expected 2 arguments, got 1', ("error(p.makedev, 1) == 'TypeError: makedev expected 2 arguments, got 1'", got)
if darwin:
    assert (got := p.major(-1)) == 255, ('p.major(-1) == 255', got)
    assert (got := p.makedev(-1, 0)) == 18446744073692774400, ('p.makedev(-1, 0) == 18446744073692774400', got)
    assert (got := error(p.makedev, 2 ** 40, 1)) == 'OverflowError: Python int too large to convert to C dev_t', ("error(p.makedev, 2**40, 1) == 'OverflowError: Python int too large to convert to C dev_t'", got)
info = p.statvfs(root)
assert type(info) is os.statvfs_result and len(info) == 10 and (info.f_namemax > 0), 'type(info) is os.statvfs_result and len(info) == 10 and info.f_namemax > 0'
assert info[9] == info.f_namemax and isinstance(info.f_fsid, int), 'info[9] == info.f_namemax and isinstance(info.f_fsid, int)'
assert p.statvfs(fd).f_namemax == p.fstatvfs(fd).f_namemax == info.f_namemax, 'p.statvfs(fd).f_namemax == p.fstatvfs(fd).f_namemax == info.f_namemax'
assert p.statvfs_result((1,) * 10).f_fsid is None, 'p.statvfs_result((1,) * 10).f_fsid is None'
assert (got := error(p.statvfs, root + '/missing')) == f"FileNotFoundError: [Errno 2] No such file or directory: '{root}/missing'", ('error(p.statvfs, root + \'/missing\') == f"FileNotFoundError: [Errno 2] No such file or directory: \'{root}/missing\'"', got)
assert (got := error(p.statvfs, 1.5)) == 'TypeError: statvfs: path should be string, bytes, os.PathLike or integer, not float', ("error(p.statvfs, 1.5) == 'TypeError: statvfs: path should be string, bytes, os.PathLike or integer, not float'", got)
assert (got := error(p.fstatvfs, 'x')) == "TypeError: 'str' object cannot be interpreted as an integer", ('error(p.fstatvfs, \'x\') == "TypeError: \'str\' object cannot be interpreted as an integer"', got)
assert p.pathconf(root, 'PC_NAME_MAX') == p.pathconf(root, p.pathconf_names['PC_NAME_MAX']) > 0, "p.pathconf(root, 'PC_NAME_MAX') == p.pathconf(root, p.pathconf_names['PC_NAME_MAX']) > 0"
assert (got := p.pathconf(fd, 'PC_NAME_MAX')) == p.fpathconf(fd, 'PC_NAME_MAX'), ("p.pathconf(fd, 'PC_NAME_MAX') == p.fpathconf(fd, 'PC_NAME_MAX')", got)
assert (got := error(p.pathconf, root, 'NOPE')) == 'ValueError: unrecognized configuration name', ("error(p.pathconf, root, 'NOPE') == 'ValueError: unrecognized configuration name'", got)
assert (got := error(p.pathconf, root, 1.5)) == 'TypeError: configuration names must be strings or integers', ("error(p.pathconf, root, 1.5) == 'TypeError: configuration names must be strings or integers'", got)
assert (got := error(p.fpathconf, '.', 'PC_NAME_MAX')) == 'TypeError: argument must be an int, or have a fileno() method.', ("error(p.fpathconf, '.', 'PC_NAME_MAX') == 'TypeError: argument must be an int, or have a fileno() method.'", got)
assert isinstance(p.confstr('CS_PATH'), str) and 'CS_PATH' in p.confstr_names, "isinstance(p.confstr('CS_PATH'), str) and 'CS_PATH' in p.confstr_names"
assert (got := error(p.confstr, 'NOPE')) == 'ValueError: unrecognized configuration name', ("error(p.confstr, 'NOPE') == 'ValueError: unrecognized configuration name'", got)
assert p.sync() is None, 'p.sync() is None'
p.close(fd)
master = p.posix_openpt(p.O_RDWR | p.O_NOCTTY)
assert p.get_inheritable(master) is False, 'p.get_inheritable(master) is False'
assert p.grantpt(master) is None and p.unlockpt(master) is None, 'p.grantpt(master) is None and p.unlockpt(master) is None'
name = p.ptsname(master)
assert name.startswith('/dev/'), "name.startswith('/dev/')"
slave = p.open(name, p.O_RDWR | p.O_NOCTTY)
assert (got := p.ttyname(slave)) == name, ('p.ttyname(slave) == name', got)
p.close(slave)
p.close(master)
regular = p.open(root + '/io', p.O_RDONLY)
assert (got := error(p.ttyname, regular)) == 'OSError: [Errno 25] Inappropriate ioctl for device', ("error(p.ttyname, regular) == 'OSError: [Errno 25] Inappropriate ioctl for device'", got)
assert (got := error(p.tcgetpgrp, regular)) == 'OSError: [Errno 25] Inappropriate ioctl for device', ("error(p.tcgetpgrp, regular) == 'OSError: [Errno 25] Inappropriate ioctl for device'", got)
p.close(regular)
assert p._inputhook() == 0 and p._is_inputhook_installed() is False, 'p._inputhook() == 0 and p._is_inputhook_installed() is False'
assert (got := p._path_normpath('a//b/../c/./')) == 'a/c', ("p._path_normpath('a//b/../c/./') == 'a/c'", got)
assert (got := p._path_normpath(b'/a/../..')) == b'/', ("p._path_normpath(b'/a/../..') == b'/'", got)
assert p._path_normpath('') == '.' and p._path_normpath('//..') == '//' and (p._path_normpath('///a') == '/a'), "p._path_normpath('') == '.' and p._path_normpath('//..') == '//' and p._path_normpath('///a') == '/a'"
assert p._path_normpath('a/b/../../..') == '..' and p._path_normpath(path='./') == '.', "p._path_normpath('a/b/../../..') == '..' and p._path_normpath(path='./') == '.'"
assert (got := error(p._path_normpath, 5)) == 'TypeError: _path_normpath: path should be string, bytes or os.PathLike, not int', ("error(p._path_normpath, 5) == 'TypeError: _path_normpath: path should be string, bytes or os.PathLike, not int'", got)
assert (got := p._path_splitroot_ex('//a/b')) == ('', '//', 'a/b'), ("p._path_splitroot_ex('//a/b') == ('', '//', 'a/b')", got)
assert p._path_splitroot_ex('/a/b') == ('', '/', 'a/b') and p._path_splitroot_ex('a/b') == ('', '', 'a/b'), "p._path_splitroot_ex('/a/b') == ('', '/', 'a/b') and p._path_splitroot_ex('a/b') == ('', '', 'a/b')"
assert p._path_splitroot_ex(b'///x') == (b'', b'/', b'//x') and p._path_splitroot_ex('') == ('', '', ''), "p._path_splitroot_ex(b'///x') == (b'', b'/', b'//x') and p._path_splitroot_ex('') == ('', '', '')"
try:
    p._path_splitroot_ex(p='')
except TypeError as exc:
    assert str(exc) == 'posix._path_splitroot_ex() takes no keyword arguments', str(exc)
else:
    raise AssertionError('_path_splitroot_ex is positional-only')
assert p.NODEV == -1
import socket
left, right = socket.socketpair()
hosts = p.open('/etc/hosts', p.O_RDONLY)
assert (got := error(p.sendfile, left.fileno(), hosts, 0, -1)) == 'ValueError: count cannot be negative', got
p.close(hosts)
left.close()
right.close()
assert (got := error(time.gmtime, 1, 2)) == 'TypeError: gmtime() takes at most 1 argument (2 given)', ("error(time.gmtime, 1, 2) == 'TypeError: gmtime() takes at most 1 argument (2 given)'", got)
assert (got := error(time.strftime)) == 'TypeError: strftime() takes at least 1 argument (0 given)', ("error(time.strftime) == 'TypeError: strftime() takes at least 1 argument (0 given)'", got)
assert (got := error(time.asctime, x=1)) == 'TypeError: asctime() takes no keyword arguments', ("error(time.asctime, x=1) == 'TypeError: asctime() takes no keyword arguments'", got)
assert (got := error(time.asctime, 1, 2)) == 'TypeError: asctime expected at most 1 argument, got 2', ("error(time.asctime, 1, 2) == 'TypeError: asctime expected at most 1 argument, got 2'", got)
assert (got := error(time.clock_settime_ns)) == 'TypeError: clock_settime() takes exactly 2 arguments (0 given)', ("error(time.clock_settime_ns) == 'TypeError: clock_settime() takes exactly 2 arguments (0 given)'", got)
assert (got := error(time.clock_getres)) == 'TypeError: clock_getres() takes exactly 1 argument (0 given)', ("error(time.clock_getres) == 'TypeError: clock_getres() takes exactly 1 argument (0 given)'", got)
assert (got := error(time.strptime, x=1)) == 'TypeError: strptime() takes no keyword arguments', ("error(time.strptime, x=1) == 'TypeError: strptime() takes no keyword arguments'", got)
"#,
        Some(&directory),
    );
}
