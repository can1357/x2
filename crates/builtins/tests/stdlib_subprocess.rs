//! `_posixsubprocess` and the unmodified `subprocess.py` on it, against CPython 3.15.2.
//!
//! By-design budget: two Match-driver interpreters, run one at a time (they fork): one
//! stdlib program without GC stress (about twenty short child processes and one 0.3 s
//! timeout), one native-only `fork_exec` program under GC stress.

mod support;

use std::sync::Mutex;

use objects::{Gc, dict, intern};
use vm::{Driver, VmThread, call, function};

/// Serialises this target's interpreters: they fork, and the child of a `preexec_fn` runs Python.
static PROCESS: Mutex<()> = Mutex::new(());

fn interpreter(stress: bool) -> Box<vm::Interpreter> {
    let mut interp = support::start(support::config(Driver::Match, false, stress));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm::import::register_native(
        vm,
        "_posixsubprocess",
        builtins::stdlib::posixsubprocess::init,
    );
    vm::import::register_native(vm, "fcntl", builtins::stdlib::fcntl::init);
    interp
}

fn run(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<subprocess test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<dict::Dict>::exact(globals).expect("namespace");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("key");
    let main = intern::intern_static(&mut vm.rt, "__main__").expect("main");
    dict::setitem(&mut vm.rt, namespace, key, main).expect("module name");
    let builtins = vm.builtins();
    let function = function::new(vm, code, globals, builtins).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

/// `subprocess.run`/`Popen` through `fork_exec` (and `posix_spawn` for `close_fds=False`).
#[test]
fn subprocess_runs_pipes_errors_timeouts_and_child_setup() {
    let _guard = PROCESS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
import errno
import os
import subprocess
r = subprocess.run(['/bin/echo', 'hello', 'world'], capture_output=True)
assert (r.returncode, r.stdout, r.stderr) == (0, b'hello world\n', b''), r
r = subprocess.run(['/bin/sh', '-c', 'echo out; echo err 1>&2; exit 3'], capture_output=True, text=True)
assert (r.returncode, r.stdout, r.stderr) == (3, 'out\n', 'err\n'), r
r = subprocess.run('echo $X2_TEST_VAR', shell=True, capture_output=True, env={'X2_TEST_VAR': 'value', 'PATH': '/bin:/usr/bin'})
assert r.stdout == b'value\n', r
r = subprocess.run(['/bin/sh', '-c', 'pwd'], capture_output=True, cwd='/')
assert r.stdout == b'/\n', r
r = subprocess.run(['sh', '-c', 'echo found'], capture_output=True)
assert r.stdout == b'found\n', r
r = subprocess.run(['./sh', '-c', 'pwd'], cwd='/bin', capture_output=True, start_new_session=True)
assert r.returncode == 0 and r.stdout == b'/bin\n', r
p = subprocess.Popen(['/bin/cat'], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
out, err = p.communicate(b'payload')
assert (got := (out, err, p.returncode)) == (b'payload', None, 0), ("(out, err, p.returncode) == (b'payload', None, 0)", got)
assert (got := subprocess.check_output(['/bin/echo', 'x'])) == b'x\n', ("subprocess.check_output(['/bin/echo', 'x']) == b'x\\n'", got)
try:
    subprocess.check_call(['/bin/sh', '-c', 'exit 2'])
except subprocess.CalledProcessError as e:
    assert e.returncode == 2 and str(e) == "Command ['/bin/sh', '-c', 'exit 2'] returned non-zero exit status 2.", str(e)
else:
    raise AssertionError('no CalledProcessError')
for args, kwargs, kind, filename in [(['/nonexistent/x2-program'], {}, FileNotFoundError, '/nonexistent/x2-program'), (['x2-no-such-command-xyz'], {}, FileNotFoundError, 'x2-no-such-command-xyz'), (['/bin/echo'], {'cwd': '/nonexistent-x2-dir'}, FileNotFoundError, '/nonexistent-x2-dir'), (['/etc'], {}, PermissionError, '/etc')]:
    try:
        subprocess.run(args, **kwargs)
    except kind as e:
        assert e.filename == filename, (e, filename)
        assert str(e) == f'[Errno {e.errno}] {os.strerror(e.errno)}: {filename!r}', str(e)
    else:
        raise AssertionError(args)
try:
    subprocess.run(['/bin/sleep', '10'], timeout=0.3)
except subprocess.TimeoutExpired as e:
    assert e.timeout == 0.3 and str(e) == "Command '['/bin/sleep', '10']' timed out after 0.3 seconds", str(e)
else:
    raise AssertionError('no timeout')
r = subprocess.run(['/bin/sh', '-c', 'echo $X2_PRE'], capture_output=True, preexec_fn=lambda: os.putenv('X2_PRE', 'from-child'))
assert r.stdout == b'from-child\n', r
assert os.environ.get('X2_PRE') is None, "os.environ.get('X2_PRE') is None"
try:
    subprocess.run(['/bin/echo'], preexec_fn=lambda: 1 / 0)
except subprocess.SubprocessError as e:
    assert type(e) is subprocess.SubprocessError and str(e) == 'Exception occurred in preexec_fn.', "type(e) is subprocess.SubprocessError and str(e) == 'Exception occurred in preexec_fn.'"
else:
    raise AssertionError('preexec_fn error lost')
read_end, write_end = os.pipe()
other_read, other_write = os.pipe()
os.set_inheritable(other_write, True)
r = subprocess.run(['/bin/sh', '-c', f'echo passed >&{write_end}; echo leaked >&{other_write}'], pass_fds=(write_end,), capture_output=True)
os.close(write_end)
os.close(other_write)
assert (got := os.read(read_end, 100)) == b'passed\n', ("os.read(read_end, 100) == b'passed\\n'", got)
assert (got := os.read(other_read, 100)) == b'', ("os.read(other_read, 100) == b''", got)
assert r.returncode != 0, 'r.returncode != 0'
os.close(read_end)
os.close(other_read)
r = subprocess.run(['/bin/sh', '-c', 'umask'], umask=23, capture_output=True)
assert r.stdout == b'0027\n', r
r = subprocess.run(['/bin/echo', 'spawned'], close_fds=False, capture_output=True)
assert r.stdout == b'spawned\n', r
r = subprocess.run(['/bin/sh', '-c', 'kill -TERM $$'])
assert r.returncode == -15, r
"#,
    );
}

/// Argument checks in CPython's order, and the `OSError:hex:` error-pipe record.
#[test]
fn fork_exec_arguments_and_the_error_pipe_protocol_under_gc_stress() {
    let _guard = PROCESS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut interp = interpreter(true);
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
import _posixsubprocess
import os
assert (got := _posixsubprocess.__doc__) == 'A POSIX helper for the subprocess module.', ("_posixsubprocess.__doc__ == 'A POSIX helper for the subprocess module.'", got)
args = [[b'true'], (b'/usr/bin/true', b'/bin/true'), True, (), None, None, -1, -1, -1, -1, -1, -1, 0, 3, True, False, -1, None, None, None, -1, None]

def error(index, value):
    trial = list(args)
    trial[index] = value
    try:
        _posixsubprocess.fork_exec(*trial)
    except Exception as e:
        return f'{type(e).__name__}: {e}'
    raise AssertionError(index)
try:
    _posixsubprocess.fork_exec()
except TypeError as e:
    assert str(e) == 'fork_exec expected 22 arguments, got 0', str(e)
try:
    _posixsubprocess.fork_exec(*args, x=1)
except TypeError as e:
    assert str(e) == '_posixsubprocess.fork_exec() takes no keyword arguments', str(e)
assert (got := error(3, None)) == 'TypeError: fork_exec() argument 4 must be tuple, not None', ("error(3, None) == 'TypeError: fork_exec() argument 4 must be tuple, not None'", got)
assert (got := error(3, (5, 3))) == 'ValueError: bad value(s) in fds_to_keep', ("error(3, (5, 3)) == 'ValueError: bad value(s) in fds_to_keep'", got)
assert (got := error(3, (-1,))) == 'ValueError: bad value(s) in fds_to_keep', ("error(3, (-1,)) == 'ValueError: bad value(s) in fds_to_keep'", got)
assert (got := error(3, ('a',))) == 'ValueError: bad value(s) in fds_to_keep', ("error(3, ('a',)) == 'ValueError: bad value(s) in fds_to_keep'", got)
assert (got := error(6, None)) == "TypeError: 'NoneType' object cannot be interpreted as an integer", ('error(6, None) == "TypeError: \'NoneType\' object cannot be interpreted as an integer"', got)
assert (got := error(12, 2 ** 40)) == 'OverflowError: Python int too large to convert to C int', ("error(12, 2**40) == 'OverflowError: Python int too large to convert to C int'", got)
assert (got := error(13, 2)) == 'ValueError: errpipe_write must be >= 3', ("error(13, 2) == 'ValueError: errpipe_write must be >= 3'", got)
assert (got := error(1, [1])) == 'TypeError: expected bytes, int found', ("error(1, [1]) == 'TypeError: expected bytes, int found'", got)
assert (got := error(1, 5)) == "TypeError: object of type 'int' has no len()", ('error(1, 5) == "TypeError: object of type \'int\' has no len()"', got)
assert (got := error(0, 5)) == 'TypeError: argv must be a tuple', ("error(0, 5) == 'TypeError: argv must be a tuple'", got)
assert (got := error(0, [1])) == 'TypeError: expected str, bytes or os.PathLike object, not int', ("error(0, [1]) == 'TypeError: expected str, bytes or os.PathLike object, not int'", got)
assert (got := error(4, 5)) == 'TypeError: expected str, bytes or os.PathLike object, not int', ("error(4, 5) == 'TypeError: expected str, bytes or os.PathLike object, not int'", got)
assert (got := error(5, [1])) == 'TypeError: expected bytes, int found', ("error(5, [1]) == 'TypeError: expected bytes, int found'", got)
assert (got := error(17, 'x')) == 'TypeError: gid should be integer, not str', ("error(17, 'x') == 'TypeError: gid should be integer, not str'", got)
assert (got := error(18, (1,))) == 'TypeError: setgroups argument must be a list', ("error(18, (1,)) == 'TypeError: setgroups argument must be a list'", got)
assert (got := error(18, ['a'])) == 'TypeError: extra_groups must be integers', ("error(18, ['a']) == 'TypeError: extra_groups must be integers'", got)
assert (got := error(19, 'x')) == 'TypeError: uid should be integer, not str', ("error(19, 'x') == 'TypeError: uid should be integer, not str'", got)
read_end, write_end = os.pipe()
spare = os.dup(write_end)
os.close(write_end)
pid = _posixsubprocess.fork_exec([b'x'], (b'/nonexistent/x2-a', b'/nonexistent/x2-b'), True, (spare,), None, None, -1, -1, -1, -1, -1, -1, read_end, spare, True, False, -1, None, None, None, -1, None)
os.close(spare)
data = b''
while (chunk := os.read(read_end, 100)):
    data += chunk
os.close(read_end)
assert data == b'OSError:2:', data
assert (got := os.waitpid(pid, 0)) == (pid, 255 << 8), ('os.waitpid(pid, 0) == (pid, 255 << 8)', got)
# Unlike fork_exec, Node has no use for a failed child. The direct Darwin spawn
# result has no pid or error-pipe payload, and preserves PATH error precedence.
import sys
if sys.platform == 'darwin':
    import errno
    for paths, cwd, expected in [
        ((b'/etc/passwd', b'/nonexistent/x2-b'), None, errno.EACCES),
        ((b'/bin/sh',), '/nonexistent/x2-cwd', errno.ENOENT),
    ]:
        rd, wr = os.pipe()
        result = _posixsubprocess._node_spawn([b'x'], paths, True, (wr,), cwd, None, -1, -1, -1, -1, -1, -1, rd, wr, True, False, -1, None, None, None, -1, None)
        os.close(wr)
        assert (result, os.read(rd, 100)) == (-expected, b''), result
        os.close(rd)
"#,
    );
}
