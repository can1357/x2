//! `_x2.private_os_state(*, cwd=None, environ=None)` (ADR 0207): per-subinterpreter
//! working directory and environment isolation across concurrent threads, `open`/`io.open`/
//! `FileIO`, `posix` path operations, `dir_fd`, `chdir`/`fchdir`, `pathlib`, `os.environ`/
//! `putenv`/`unsetenv`, imports from relative `sys.path` (including `''`), child processes
//! (`subprocess`, `posix_spawn*`, `os.system`, `os.popen`), and `threading` threads inside the
//! subinterpreter.
//!
//! Budget: one deep Match-driver interpreter running the full Python scenario suite.

#![cfg(all(unix, not(target_os = "emscripten")))]

mod support;

use std::sync::{Mutex, PoisonError};

use objects::{Gc, dict, intern};
use vm::{call, function};

static PROCESS: Mutex<()> = Mutex::new(());

fn run(source: &str) {
    let _guard = PROCESS.lock().unwrap_or_else(PoisonError::into_inner);
    let mut interp = support::start(support::deep_config());
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let unit = support::compile(vm, source, "<x2 private_os_state test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<dict::Dict>::exact(globals).expect("namespace");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("key");
    let main = intern::intern_static(&mut vm.rt, "__main__").expect("main");
    dict::setitem(&mut vm.rt, namespace, key, main).expect("module name");
    let builtins = vm.builtins();
    let func = function::new(vm, code, globals, builtins).expect("function");
    call::run_with_locals(vm, func, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn private_os_state_isolates_concurrent_subinterpreters_without_mutating_main() {
    support::deep(|| {
        run(r#"
import _x2
import concurrent.interpreters as ci
import os
import pathlib
import tempfile
import threading

main_cwd_before = os.getcwd()
main_env_before = dict(os.environ)

# 1. Calling in the main interpreter raises RuntimeError; positional args raise TypeError.
try:
    _x2.private_os_state()
except RuntimeError:
    pass
else:
    raise AssertionError("private_os_state() in main did not raise RuntimeError")

try:
    _x2.private_os_state("/tmp")
except TypeError:
    pass
else:
    raise AssertionError("positional arg did not raise TypeError")

with tempfile.TemporaryDirectory() as root:
    dir_a = os.path.realpath(os.path.join(root, "alpha"))
    dir_b = os.path.realpath(os.path.join(root, "beta"))
    sub_a = os.path.join(dir_a, "nested")
    sub_b = os.path.join(dir_b, "nested")
    os.makedirs(sub_a)
    os.makedirs(sub_b)
    with open(os.path.join(dir_a, "mod.py"), "w") as f:
        f.write("TAG = 'from_alpha'\n")
    with open(os.path.join(dir_b, "mod.py"), "w") as f:
        f.write("TAG = 'from_beta'\n")
    with open(os.path.join(sub_a, "relmod.py"), "w") as f:
        f.write("REL = 'nested_alpha'\n")
    with open(os.path.join(sub_b, "relmod.py"), "w") as f:
        f.write("REL = 'nested_beta'\n")
    not_a_dir = os.path.join(root, "plain_file")
    with open(not_a_dir, "w") as f:
        f.write("x")

    # 2. Validation inside a subinterpreter: non-directory cwd, non-str environ, bad key.
    check_interp = ci.create()
    check_interp.prepare_main(not_a_dir=not_a_dir, missing_dir=os.path.join(root, "nope"))
    check_interp.exec("""
import _x2
try:
    _x2.private_os_state(cwd=not_a_dir)
except NotADirectoryError:
    pass
else:
    raise AssertionError("file cwd did not raise NotADirectoryError")

try:
    _x2.private_os_state(cwd=missing_dir)
except FileNotFoundError:
    pass
else:
    raise AssertionError("missing cwd did not raise FileNotFoundError")

try:
    _x2.private_os_state(environ={1: "a"})
except TypeError:
    pass
else:
    raise AssertionError("int key did not raise TypeError")

try:
    _x2.private_os_state(environ={"A=B": "1"})
except ValueError:
    pass
else:
    raise AssertionError("key with '=' did not raise ValueError")
""")
    check_interp.close()

    # 3. Two subinterpreters with different private cwd & env running concurrently in two threads.
    interp_a = ci.create()
    interp_b = ci.create()
    barrier = threading.Barrier(2)
    out_a = ci.create_queue()
    out_b = ci.create_queue()
    path_env = os.environ.get("PATH", "/bin:/usr/bin")

    worker_script = """
import _x2
import io
import os
import pathlib
import subprocess
import sys
import threading

# Pre-import os before calling private_os_state so we verify os.environ updates immediately.
_ = os.environ.get("PATH")

_x2.private_os_state(cwd=my_dir, environ={"X": my_x, "PATH": path_env})

# os.getcwd / getcwdb / pathlib.Path('.').resolve()
assert os.getcwd() == my_dir, (os.getcwd(), my_dir)
assert os.getcwdb() == os.fsencode(my_dir)
assert str(pathlib.Path(".").resolve()) == my_dir

# os.environ / os.getenv reflect private env immediately and writes stay private.
assert os.environ["X"] == my_x
assert os.getenv("X") == my_x
assert "X2_MAIN_ONLY" not in os.environ
os.environ["LOCAL_WRITE"] = my_tag
assert os.environ["LOCAL_WRITE"] == my_tag
os.putenv("PUTENV_VAR", my_tag)

# open / io.open / FileIO on relative paths
with open("f.txt", "w") as fh:
    fh.write(my_tag)
with io.open("f.txt", "r") as fh:
    assert fh.read() == my_tag
with io.FileIO("f2.txt", "w") as fh:
    fh.write(my_tag.encode())

# os.listdir() and os.scandir() defaulting to '.'
entries = set(os.listdir())
assert {"f.txt", "f2.txt", "mod.py", "nested"}.issubset(entries), entries
scanned = {e.name: (e.path, e.is_file()) for e in os.scandir()}
assert scanned["f.txt"] == ("./f.txt", True), scanned["f.txt"]

# posix mutations on relative paths: mkdir, rename, symlink, readlink, link, stat, chmod, utime, access, unlink
os.mkdir("sub_created")
assert os.path.isdir("sub_created")
os.rename("f2.txt", "f2_renamed.txt")
assert os.access("f2_renamed.txt", os.R_OK)
os.chmod("f2_renamed.txt", 0o644)
os.utime("f2_renamed.txt", (1_700_000_000, 1_700_000_000))
assert int(os.stat("f2_renamed.txt").st_mtime) == 1_700_000_000
os.link("f2_renamed.txt", "f2_hard.txt")
os.symlink("f2_renamed.txt", "f2_sym.txt")
assert os.readlink("f2_sym.txt") == "f2_renamed.txt"
assert os.lstat("f2_sym.txt").st_ino != os.stat("f2_sym.txt").st_ino
os.unlink("f2_sym.txt")
os.unlink("f2_hard.txt")
os.unlink("f2_renamed.txt")
os.rmdir("sub_created")

# Paths relative to an explicit dir_fd stay relative to that fd, NOT private cwd.
dfd = os.open(other_dir, os.O_RDONLY)
try:
    with open(os.open("from_dirfd.txt", os.O_CREAT | os.O_WRONLY, 0o644, dir_fd=dfd), "w") as fh:
        fh.write("dirfd_ok")
    assert os.stat("from_dirfd.txt", dir_fd=dfd).st_size == 8
    os.unlink("from_dirfd.txt", dir_fd=dfd)
finally:
    os.close(dfd)

# Empty path still raises FileNotFoundError (never resolves to private cwd).
try:
    os.stat("")
except FileNotFoundError:
    pass
else:
    raise AssertionError("os.stat('') did not raise FileNotFoundError")

# import resolved from '' and relative sys.path entries
if "" not in sys.path:
    sys.path.insert(0, "")
import mod
assert mod.TAG == "from_" + my_tag, mod.TAG
sys.path.insert(0, "nested")
import relmod
assert relmod.REL == "nested_" + my_tag, relmod.REL

# Child processes inherit private cwd and private environ:
# subprocess.run(['pwd']) and subprocess.run(['sh', '-c', 'echo $X'])
p_pwd = subprocess.run(["pwd"], capture_output=True, text=True, check=True)
assert p_pwd.stdout.strip() == my_dir, (p_pwd.stdout, my_dir)
p_env = subprocess.run(["sh", "-c", "echo $X:$LOCAL_WRITE:$PUTENV_VAR"], capture_output=True, text=True, check=True)
assert p_env.stdout.strip() == f"{my_x}:{my_tag}:{my_tag}", p_env.stdout

# os.popen
with os.popen("pwd; echo $X") as fp:
    lines = [line.strip() for line in fp.read().splitlines()]
assert lines == [my_dir, my_x], lines

# os.system
rc = os.system("pwd > sys_pwd.txt && echo $X > sys_x.txt")
assert rc == 0, rc
with open("sys_pwd.txt") as fh:
    assert fh.read().strip() == my_dir
with open("sys_x.txt") as fh:
    assert fh.read().strip() == my_x

# os.posix_spawnp with env=None inherits private cwd and private env
r_fd, w_fd = os.pipe()
pid = os.posix_spawnp(
    "sh",
    ["sh", "-c", "pwd; echo $X"],
    None,
    file_actions=[(os.POSIX_SPAWN_DUP2, w_fd, 1), (os.POSIX_SPAWN_CLOSE, r_fd)],
)
os.close(w_fd)
data = b""
while True:
    chunk = os.read(r_fd, 1024)
    if not chunk:
        break
    data += chunk
os.close(r_fd)
_, st = os.waitpid(pid, 0)
assert os.waitstatus_to_exitcode(st) == 0
assert [l.strip() for l in data.decode().splitlines()] == [my_dir, my_x], data

# Threads started in the interpreter share the same private cwd and environ.
child_res = []
def thread_worker():
    child_res.append((os.getcwd(), os.environ["X"], open("f.txt").read()))
th = threading.Thread(target=thread_worker)
th.start()
th.join()
assert child_res == [(my_dir, my_x, my_tag)], child_res

# os.chdir and os.fchdir update only this interpreter's private cwd.
orig_fd = os.open(".", os.O_RDONLY)
try:
    os.chdir("nested")
    assert os.getcwd() == os.path.join(my_dir, "nested")
    os.fchdir(orig_fd)
    assert os.getcwd() == my_dir
finally:
    os.close(orig_fd)

# unsetenv removes from private env without touching process env; re-calling private_os_state resets.
del os.environ["X"]
assert "X" not in os.environ
os.unsetenv("PUTENV_VAR")
p_after_unset = subprocess.run(["sh", "-c", "echo X=${X:-none} P=${PUTENV_VAR:-none}"], capture_output=True, text=True, check=True)
assert p_after_unset.stdout.strip() == "X=none P=none", p_after_unset.stdout

_x2.private_os_state(cwd="nested", environ={"RESET": "yes", "PATH": path_env})
assert os.getcwd() == os.path.join(my_dir, "nested")
assert dict(os.environ) == {"RESET": "yes", "PATH": path_env}

out.put(("ok", my_tag))
"""

    interp_a.prepare_main(
        my_dir=dir_a, other_dir=dir_b, my_x="val_alpha", my_tag="alpha", path_env=path_env, out=out_a
    )
    interp_b.prepare_main(
        my_dir=dir_b, other_dir=dir_a, my_x="val_beta", my_tag="beta", path_env=path_env, out=out_b
    )

    errors = []
    def run_worker(interp, script):
        try:
            barrier.wait(timeout=5.0)
            interp.exec(script)
        except BaseException as exc:
            errors.append(exc)

    ta = threading.Thread(target=run_worker, args=(interp_a, worker_script))
    tb = threading.Thread(target=run_worker, args=(interp_b, worker_script))
    ta.start()
    tb.start()
    ta.join(timeout=15.0)
    tb.join(timeout=15.0)
    assert not ta.is_alive() and not tb.is_alive()
    assert not errors, errors
    assert out_a.get(timeout=5.0) == ("ok", "alpha")
    assert out_b.get(timeout=5.0) == ("ok", "beta")

    # Verify files landed in their respective directories.
    assert open(os.path.join(dir_a, "f.txt")).read() == "alpha"
    assert open(os.path.join(dir_b, "f.txt")).read() == "beta"

    # 4. Calling private_os_state() with no args resets to process cwd & copy of process env.
    interp_a.exec("""
import _x2, os
_x2.private_os_state()
""")
    assert interp_a.call(eval, "__import__('os').getcwd()") == main_cwd_before
    interp_a.close()
    interp_b.close()

# 5. Main interpreter's cwd and environ are completely unchanged!
assert os.getcwd() == main_cwd_before, (os.getcwd(), main_cwd_before)
assert dict(os.environ) == main_env_before
assert "X" not in os.environ or os.environ["X"] == main_env_before.get("X")
assert "LOCAL_WRITE" not in os.environ
assert "PUTENV_VAR" not in os.environ
assert "RESET" not in os.environ
"#);
    });
}
