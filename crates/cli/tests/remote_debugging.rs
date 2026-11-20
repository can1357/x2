//! The listener reserves its socket before Python runs and claims no extra fd while idle.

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


def listener_before(first_fd):
    expected = address(posix.getpid())
    for fd in range(first_fd):
        try:
            listener = socket(fileno=fd)
        except OSError:
            continue
        try:
            if listener.getsockname() == expected:
                return fd
        finally:
            listener.detach()
    raise AssertionError(f'no listener at {expected!r} before first open returned {first_fd}')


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

pid = posix.fork()
if pid == 0:
    first_fd = posix.open('/dev/null', posix.O_RDONLY)
    assert listener_before(first_fd) == listener_fd, 'the inherited socket was not replaced'
    check_idle_listener(first_fd)
    posix.close(first_fd)
    sys.exit(0)
assert posix.waitpid(pid, 0) == (pid, 0)

# A child whose listener cannot bind must release the inherited fd and still run Python.
# Restoring the limit after fork must not let an asynchronous bind reserve the slot again.
limit = resource.getrlimit(resource.RLIMIT_NOFILE)
resource.setrlimit(resource.RLIMIT_NOFILE, (listener_fd, limit[1]))
pid = posix.fork()
resource.setrlimit(resource.RLIMIT_NOFILE, limit)
if pid == 0:
    first_fd = posix.open('/dev/null', posix.O_RDONLY)
    assert first_fd == listener_fd, (first_fd, listener_fd)
    assert sys.is_remote_debug_enabled()
    posix.close(first_fd)
    sys.exit(0)
assert posix.waitpid(pid, 0) == (pid, 0)
if sys.platform == 'darwin':
    posix.stat(address(posix.getpid()))  # child teardown must not unlink the parent's socket
";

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
