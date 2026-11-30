//! The listener reserves its socket before Python runs and claims no extra fd while idle; the
//! listener thread binds it (ADR 0215), so its name may appear a moment later.

mod support;

use std::process::Command;

const SOURCE: &str = r"
import posix
first_fd = posix.open('/dev/null', posix.O_RDONLY)

from _socket import socket
from errno import EBADF
import resource
import sys
import time


def address(pid):
    if sys.platform == 'linux':
        return f'\x00x2-debug-{pid}'.encode()
    return f'/tmp/x2-{posix.getuid()}/{pid}'


def socket_address(fd):
    try:
        listener = socket(fileno=fd)
    except OSError:
        return None
    try:
        return listener.getsockname()
    finally:
        listener.detach()


def listener_before(first_fd):
    expected = address(posix.getpid())
    deadline = time.monotonic() + 5
    while True:
        for fd in range(first_fd):
            if socket_address(fd) == expected:
                return fd
        if time.monotonic() > deadline:
            raise AssertionError(f'no listener at {expected!r} before first open returned {first_fd}')
        time.sleep(0.001)


def check_idle_listener(source):
    # Let the worker reach its idle wait. A blocking Linux accept can reserve an fd
    # that fstat calls free, but dup2 cannot claim (EBUSY).
    time.sleep(0.02)
    for fd in range(3, source + 8):
        try:
            posix.fstat(fd)
        except OSError as error:
            assert error.errno == EBADF, (fd, error)
            assert posix.dup2(source, fd) == fd
            posix.close(fd)


listener_fd = listener_before(first_fd)
check_idle_listener(first_fd)
posix.close(first_fd)

parent_address = address(posix.getpid())
read_fd, write_fd = posix.pipe()
pid = posix.fork()
if pid == 0:
    first_fd = posix.open('/dev/null', posix.O_RDONLY)
    child_listener_fd = listener_before(first_fd)
    assert socket_address(listener_fd) != parent_address, 'the inherited socket is still open'
    check_idle_listener(first_fd)
    posix.close(first_fd)
    posix.write(write_fd, str(child_listener_fd).encode())
    sys.exit(0)
assert posix.waitpid(pid, 0) == (pid, 0)
child_listener_fd = int(posix.read(read_fd, 32))

# A child whose listener cannot bind must release the inherited fd and still run Python.
# Restoring the limit after fork must not let an asynchronous bind reserve the slot again.
limit = resource.getrlimit(resource.RLIMIT_NOFILE)
# Keep both pipe ends open across both forks so the sibling gets the same fd layout.
# Darwin's fork bookkeeping can free lower slots (e.g. kqueues are not inherited).
resource.setrlimit(resource.RLIMIT_NOFILE, (child_listener_fd, limit[1]))
pid = posix.fork()
resource.setrlimit(resource.RLIMIT_NOFILE, limit)
if pid == 0:
    first_fd = posix.open('/dev/null', posix.O_RDONLY)
    assert first_fd == child_listener_fd, (first_fd, child_listener_fd)
    assert socket_address(listener_fd) != parent_address, 'the inherited socket is still open'
    assert sys.is_remote_debug_enabled()
    posix.close(first_fd)
    sys.exit(0)
assert posix.waitpid(pid, 0) == (pid, 0)
posix.close(read_fd)
posix.close(write_fd)
if sys.platform == 'darwin':
    posix.stat(address(posix.getpid()))  # child teardown must not unlink the parent's socket
";

/// Attaches to a child the moment it starts (its listener may still be binding), then checks
/// that a child which exits normally leaves no socket file behind.
const ATTACH_AT_START: &str = r"
import os, subprocess, sys
import _remote_debugging

x2 = sys.argv[1]
child = subprocess.Popen([x2, '-S', '-c', 'import time; time.sleep(30)'])
try:
    frames = _remote_debugging.RemoteUnwinder(child.pid).get_stack_trace()
    assert frames is not None
finally:
    child.kill()
    child.wait()

child = subprocess.run([x2, '-S', '-c', 'import os; print(os.getpid())'], capture_output=True, text=True, check=True)
if sys.platform == 'darwin':
    assert not os.path.exists(f'/tmp/x2-{os.getuid()}/{child.stdout.strip()}')
";

#[test]
fn a_just_started_process_is_attachable_and_cleans_up() {
    let x2 = support::x2();
    let output = Command::new(&x2)
        .args(["-E", "-c", ATTACH_AT_START])
        .arg(&x2)
        .output()
        .expect("run x2");
    assert!(
        output.status.success(),
        "x2 failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn listener_fds_are_reserved_before_running_python() {
    let output = Command::new(support::x2())
        .args(["--jit=off", "--baseline=off", "-E", "-S", "-c", SOURCE])
        .output()
        .expect("run x2");
    assert!(
        output.status.success(),
        "x2 failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}
