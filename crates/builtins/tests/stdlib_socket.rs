//! `_socket` against CPython 3.15.2: every expected value and message below was checked
//! by running the same program under the oracle interpreter.

#[path = "../../vm/tests/support/mod.rs"]
mod support;

use std::sync::{Mutex, PoisonError};

use abi::Value;
use objects::{Gc, call, dict, intern, string};

// Installing builtins claims the process-global signal bridge, and `_socket` keeps a
// process-wide default timeout: serialize every VM's lifetime.
static PROCESS: Mutex<()> = Mutex::new(());

// Budget by design: seven serialized Match/non-reentry interpreters. One small
// native-only program stresses GC; the stdlib (`socket.py`, `selectors`, `asyncio`)
// programs run without stress on one driver.
fn execute(source: &str) {
    execute_configured(source, support::config(vm::Driver::Match, false, false));
}

fn execute_deep(source: &'static str) {
    support::deep(move || execute_configured(source, support::deep_config()));
}

fn execute_configured(source: &str, config: vm::VmConfig) {
    let _process = PROCESS.lock().unwrap_or_else(PoisonError::into_inner);
    let mut interp = start_socket_vm(config);
    let vm = interp.main_context_mut();
    let namespace = dict::new(&mut vm.rt).expect("globals");
    exec_in(vm, namespace, source);
}

fn start_socket_vm(config: vm::VmConfig) -> Box<vm::Interpreter> {
    let mut interp = support::start(config);
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm::import::register_native(vm, "_socket", builtins::stdlib::socket::init);
    vm::import::register_native(vm, "select", builtins::stdlib::select::init);
    interp
}

/// Runs `source` with `exec` in the globals `namespace`.
fn exec_in(vm: &mut vm::VmThread, namespace: Value, source: &str) {
    let key = intern::intern_static(&mut vm.rt, "exec").expect("exec name");
    let builtins = Gc::<dict::Dict>::exact(vm.builtins()).expect("builtins namespace");
    let exec = dict::getitem(&mut vm.rt, builtins, key).expect("exec builtin");
    let source = string::from_str(&mut vm.rt, source).expect("Python source");
    call::call(&mut vm.rt, exec, &[source, namespace], Value::NONE)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

/// A batch of sockets without descriptors (closed, detached) has no work to finalize: each
/// `__del__` would do nothing, so a collection frees it instead of queueing it. Reopening
/// it with `__init__` arms the finalizer again, and a `__del__` its class, an ancestor or a
/// new base gives it later still runs (CPython 3.15.2 runs the same program).
#[test]
fn descriptorless_sockets_skip_finalization_until_reopened_or_given_a_del() {
    let _process = PROCESS.lock().unwrap_or_else(PoisonError::into_inner);
    let mut interp = start_socket_vm(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    let namespace = dict::new(&mut vm.rt).expect("globals");
    exec_in(
        vm,
        namespace,
        r"
import socket, _socket, gc, os, warnings
gc.collect()
a, b = socket.socketpair()
raw = _socket.socket(socket.AF_INET, socket.SOCK_STREAM)
a.close()
os.close(b.detach())
raw.close()
del a, b, raw
",
    );
    let queued = vm.rt.heap().stats().finalizers_queued;
    exec_in(vm, namespace, "gc.collect()\n");
    assert_eq!(
        vm.rt.heap().stats().finalizers_queued,
        queued,
        "an entirely descriptorless batch was queued for finalization"
    );
    exec_in(
        vm,
        namespace,
        r"
log = []
def gone(fd):
    try:
        os.fstat(fd)
    except OSError:
        return True
    return False
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter('always')
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.close()
    s.__init__(socket.AF_INET, socket.SOCK_STREAM)
    first = s.fileno()
    raw = _socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    os.close(raw.detach())
    _socket.socket.__init__(raw, socket.AF_INET, socket.SOCK_STREAM)
    second = raw.fileno()
    del s, raw
    gc.collect()
messages = sorted(str(w.message).split(' fd=')[0] for w in caught)
assert messages == ['unclosed <socket object,', 'unclosed <socket.socket'], messages
assert gone(first) and gone(second)
class Leaf(socket.socket):
    pass
class Mid(socket.socket):
    pass
class Low(Mid):
    pass
class Mixin:
    def __del__(self):
        log.append(('mixin', self.fileno()))
class Rebased(socket.socket):
    pass
a, b, c = Leaf(), Low(), Rebased()
fds = [a.fileno(), b.fileno(), c.fileno()]
a.close(); b.close(); c.close()
Leaf.__del__ = lambda self: log.append(('leaf', self.fileno()))
Mid.__del__ = lambda self: log.append(('mid', self.fileno()))
Rebased.__bases__ = (Mixin, socket.socket)
del a, b, c
gc.collect()
assert sorted(log) == [('leaf', -1), ('mid', -1), ('mixin', -1)], log
assert all(gone(fd) for fd in fds)
# Another callback can rescue a closed socket. It must still see that socket's
# finalized flag and the collector must retain its graph through the callback.
saved = []
class Owner:
    def __del__(self):
        saved.append(self.sock)
class LeafBase(socket.socket): pass
def closed_cycle():
    sock = LeafBase()
    sock.close()
    owner = Owner()
    owner.sock = sock
    sock.owner = owner
closed_cycle()
gc.collect()
assert len(saved) == 1 and gc.is_finalized(saved[0]) and saved[0].fileno() == -1
class Late(socket.socket): pass
s = Late(); s.close(); s.keep = s; del s
Late.__del__ = lambda self: log.append(('late-cycle', self.fileno()))
gc.collect()
assert ('late-cycle', -1) in log

",
    );
}

#[test]
fn native_socketpair_under_gc_stress() {
    execute_configured(
        r"
import _socket, os
a, b = _socket.socketpair()
assert type(a) is _socket.socket and a.family == _socket.AF_UNIX and a.type == _socket.SOCK_STREAM
assert not os.get_inheritable(a.fileno()) and not os.get_inheritable(b.fileno())
assert a.send(b'payload') == 7
assert b.recv(100) == b'payload'
buffer = bytearray(4)
a.sendall(b'abcdef')
assert b.recv_into(buffer) == 4 and buffer == bytearray(b'abcd')
assert b.recv_into(buffer, 2) == 2 and buffer == bytearray(b'efcd')
view = memoryview(buffer)[1:3]
class Count:
    def __index__(self):
        try:
            view.release()
        except BufferError:
            return 1
        raise AssertionError('recv_into released the destination before parsing nbytes')
a.sendall(memoryview(b'xyz')[1:2])
assert b.recv_into(view, Count()) == 1 and buffer == bytearray(b'eycd')
view.release()
assert a.gettimeout() is None and a.getblocking() is True
a.settimeout(0.0)
assert a.gettimeout() == 0.0 and a.getblocking() is False
fd = b.detach()
assert b.fileno() == -1
_socket.close(fd)
a.close()
assert a.fileno() == -1
a.close()
",
        support::config(vm::Driver::Match, false, true),
    );
}

#[test]
fn socket_class_is_a_tracked_immutable_heap_type() {
    // CPython creates `_socket.socket` with `PyType_FromSpec` (`test_socket_type`).
    execute(
        r#"
import _socket, gc
assert gc.is_tracked(_socket.socket)
assert _socket.socket.__flags__ & (1 << 9)
assert not gc.is_tracked(int)
try:
    _socket.socket.foo = 1
except TypeError as error:
    assert str(error) == "cannot set 'foo' attribute of immutable type '_socket.socket'"
else:
    raise AssertionError('set an attribute of _socket.socket')
"#,
    );
}

#[test]
fn loopback_tcp_udp_select_and_errors() {
    execute(
        r"
import _socket as S
import select
import errno
server = S.socket(S.AF_INET, S.SOCK_STREAM)
server.setsockopt(S.SOL_SOCKET, S.SO_REUSEADDR, 1)
assert server.getsockopt(S.SOL_SOCKET, S.SO_REUSEADDR) != 0
server.bind(('127.0.0.1', 0))
server.listen()
host, port = server.getsockname()
assert host == '127.0.0.1' and 0 < port < 65536
server.setblocking(False)
client = S.socket(S.AF_INET, S.SOCK_STREAM)
client.setblocking(False)
code = client.connect_ex(('127.0.0.1', port))
assert code in (0, errno.EINPROGRESS), code
readable, writable, exceptional = select.select([server], [], [], 5)
assert readable == [server]
fd, address = server._accept()
assert address[0] == '127.0.0.1' and address[1] == client.getsockname()[1]
peer = S.socket(S.AF_INET, S.SOCK_STREAM, 0, fd)
assert peer.family == S.AF_INET and peer.type == S.SOCK_STREAM and peer.proto in (0, S.IPPROTO_TCP)
readable, writable, exceptional = select.select([], [client], [], 5)
assert writable == [client]
assert client.getsockopt(S.SOL_SOCKET, S.SO_ERROR) == 0
assert client.getpeername() == ('127.0.0.1', port)
client.sendall(b'ping' * 1000)
peer.setblocking(True)
received = b''
while len(received) < 4000:
    received += peer.recv(65536)
assert received == b'ping' * 1000
peer.send(b'pong')
select.select([client], [], [], 5)
assert client.recv(10) == b'pong'
try:
    client.recv(10)
except BlockingIOError as error:
    assert error.errno == errno.EAGAIN
else:
    raise AssertionError('non-blocking recv must fail')
peer.settimeout(0.05)
try:
    peer.recv(10)
except TimeoutError as error:
    assert str(error) == 'timed out' and error.errno is None
else:
    raise AssertionError('timeout expected')
assert peer.gettimeout() == 0.05
client.shutdown(S.SHUT_WR)
peer.settimeout(5)
assert peer.recv(10) == b''
for s in (client, peer, server):
    s.close()

udp1 = S.socket(S.AF_INET, S.SOCK_DGRAM)
udp2 = S.socket(S.AF_INET, S.SOCK_DGRAM)
udp1.bind(('127.0.0.1', 0))
udp2.bind(('127.0.0.1', 0))
assert udp1.sendto(b'datagram', udp2.getsockname()) == 8
data, source = udp2.recvfrom(100)
assert data == b'datagram' and source == udp1.getsockname()
udp2.sendto(b'back', 0, udp1.getsockname())
target = bytearray(10)
count, source = udp1.recvfrom_into(target)
assert count == 4 and target[:4] == b'back' and source == udp2.getsockname()
udp1.close(); udp2.close()

def message(f):
    try:
        f()
    except Exception as error:
        return type(error).__name__ + ': ' + str(error)
    return 'no error'
s = S.socket()
assert message(lambda: s.bind(('a',))) == 'TypeError: AF_INET address must be a pair (host, port)'
assert message(lambda: s.bind('a')) == 'TypeError: bind(): AF_INET address must be tuple, not str'
assert message(lambda: s.bind(('127.0.0.1', 70000))) == 'OverflowError: bind(): port must be 0-65535.'
assert message(lambda: s.bind(('a\0b', 1))) == 'TypeError: host name must not contain null character'
assert message(lambda: s.recv(-1)) == 'ValueError: negative buffersize in recv'
assert message(lambda: s.settimeout(-1)) == 'ValueError: Timeout value out of range'
assert message(lambda: s.settimeout('x')) == 'TypeError: must be real number, not str'
assert message(lambda: s.setsockopt(S.SOL_SOCKET, S.SO_REUSEADDR, None)) == 'TypeError: setsockopt() requires 4 arguments when the third argument is None'
assert message(lambda: s.setsockopt(S.SOL_SOCKET, S.SO_REUSEADDR, 1, 4)) == 'TypeError: setsockopt() only takes 4 arguments when the third argument is None (got int)'
assert message(lambda: s.setsockopt(S.SOL_SOCKET, S.SO_REUSEADDR, 'x')) == 'TypeError: socket option should be int, bytes-like object or None (got str)'
assert message(lambda: s.setsockopt(S.SOL_SOCKET, S.SO_REUSEADDR, 1.5)) == 'TypeError: socket option should be int, bytes-like object or None (got float)'
assert message(lambda: s.setsockopt(S.SOL_SOCKET)) == 'TypeError: setsockopt() takes at least 3 arguments (1 given)'
assert message(lambda: s.setsockopt(1, 2, 3, 4, 5)) == 'TypeError: setsockopt() takes at most 4 arguments (5 given)'
assert message(lambda: s.setsockopt(S.SOL_SOCKET, S.SO_REUSEADDR, 2**40)) == 'OverflowError: signed integer is greater than maximum'
assert s.setsockopt(S.SOL_SOCKET, S.SO_REUSEADDR, b'\x01\x00\x00\x00') is None
assert message(lambda: s.sendto(b'x')) == 'TypeError: sendto() takes 2 or 3 arguments (1 given)'
assert message(lambda: s.recv_into(b'ab')) == 'TypeError: recv_into() argument 1 must be read-write bytes-like object, not bytes'
assert message(lambda: s.recv_into(bytearray(2), 5)) == 'ValueError: buffer too small for requested bytes'
assert message(lambda: s.getsockopt(S.SOL_SOCKET, S.SO_REUSEADDR, 2000)) == 'OSError: getsockopt buflen out of range'
assert message(lambda: S.socket(fileno=-1)) == 'ValueError: negative file descriptor'
assert repr(s) == '<socket object, fd=%d, family=2, type=1, proto=0>' % s.fileno()
s.close()
assert repr(s) == '<socket object, fd=-1, family=2, type=1, proto=0>'
assert message(lambda: s.getsockname()) == 'OSError: [Errno 9] Bad file descriptor'
s6 = S.socket(S.AF_INET6)
assert message(lambda: s6.bind(('::1',))) == 'TypeError: AF_INET6 address must be a tuple (host, port[, flowinfo[, scopeid]])'
assert message(lambda: s6.bind(('::1', 0, 1 << 20))) == 'OverflowError: bind(): flowinfo must be 0-1048575.'
s6.bind(('::1', 0))
assert s6.getsockname()[0] == '::1' and len(s6.getsockname()) == 4
s6.close()
",
    );
}

#[test]
fn address_and_name_functions() {
    execute(
        r"
import _socket as S
def message(f):
    try:
        f()
    except Exception as error:
        return type(error).__name__ + ': ' + str(error)
    return 'no error'
assert S.error is OSError and S.timeout is TimeoutError and S.SocketType is S.socket
assert S.herror.__mro__[1] is OSError and S.gaierror.__module__ == 'socket'
assert S.has_ipv6 is True
assert S.inet_aton('127.0.0.1') == b'\x7f\x00\x00\x01' and S.inet_aton('127.1') == b'\x7f\x00\x00\x01'
assert S.inet_ntoa(b'\x7f\x00\x00\x01') == '127.0.0.1'
assert S.inet_pton(S.AF_INET6, '::1') == b'\x00' * 15 + b'\x01'
assert S.inet_ntop(S.AF_INET6, b'\x00' * 15 + b'\x01') == '::1'
assert S.inet_ntop(S.AF_INET, b'\x0a\x00\x00\x01') == '10.0.0.1'
assert message(lambda: S.inet_aton('x')) == 'OSError: illegal IP address string passed to inet_aton'
assert message(lambda: S.inet_ntoa(b'abc')) == 'OSError: packed IP wrong length for inet_ntoa'
assert message(lambda: S.inet_pton(S.AF_INET, 'x')) == 'OSError: illegal IP address string passed to inet_pton'
assert message(lambda: S.inet_ntop(S.AF_INET, b'abc')) == 'ValueError: invalid length of packed IP address string'
assert message(lambda: S.inet_ntop(99, b'abcd')) == 'ValueError: unknown address family 99'
assert S.htons(1) == 256 and S.ntohs(256) == 1 and S.htonl(1) == 16777216 and S.ntohl(16777216) == 1
assert message(lambda: S.htons(-1)) == 'ValueError: Cannot convert negative int'
assert message(lambda: S.htons(70000)) == 'OverflowError: Python int too large for C uint16_t'
assert message(lambda: S.htonl(1 << 32)) == 'OverflowError: Python int too large for C uint32_t'
assert S.gethostbyname('localhost') == '127.0.0.1'
assert S.gethostbyname('127.0.0.1') == '127.0.0.1'
assert S.getaddrinfo('127.0.0.1', 80, S.AF_INET, S.SOCK_STREAM) == [(2, 1, 6, '', ('127.0.0.1', 80))]
assert S.getaddrinfo('127.0.0.1', 'http', S.AF_INET, S.SOCK_STREAM, flags=S.AI_NUMERICHOST) == [(2, 1, 6, '', ('127.0.0.1', 80))]
assert S.getaddrinfo(None, 0, S.AF_INET, S.SOCK_STREAM, 0, S.AI_PASSIVE) == [(2, 1, 6, '', ('0.0.0.0', 0))]
assert message(lambda: S.getaddrinfo(1, 2)) == 'TypeError: getaddrinfo() argument 1 must be string or None'
assert message(lambda: S.getaddrinfo('x', 1.5)) == 'OSError: Int or String expected'
error = None
try:
    S.getaddrinfo('nonexistent.invalid', 80)
except S.gaierror as caught:
    error = caught
assert error is not None and isinstance(error.errno, int) and error.strerror
assert S.getnameinfo(('127.0.0.1', 80), S.NI_NUMERICHOST | S.NI_NUMERICSERV) == ('127.0.0.1', '80')
assert message(lambda: S.getnameinfo('x', 0)) == 'TypeError: getnameinfo() argument 1 must be a tuple'
assert message(lambda: S.getnameinfo(('127.0.0.1', 80, 0), 1)) == 'OSError: IPv4 sockaddr must be 2 tuple'
assert S.getservbyname('http', 'tcp') == 80 and S.getservbyport(80) == 'http'
assert S.getprotobyname('tcp') == 6
assert message(lambda: S.getservbyname('nope')) == 'OSError: service/proto not found'
assert message(lambda: S.getservbyport(99999)) == 'OverflowError: getservbyport: port must be 0-65535.'
assert message(lambda: S.getprotobyname('zz')) == 'OSError: protocol not found'
assert isinstance(S.gethostname(), str) and S.gethostname()
index, name = S.if_nameindex()[0]
assert S.if_nametoindex(name) == index and S.if_indextoname(index) == name
assert message(lambda: S.if_indextoname(-1)) == 'ValueError: Cannot convert negative int'
assert S.CMSG_LEN(0) > 0 and S.CMSG_SPACE(4) >= S.CMSG_LEN(4) == S.CMSG_LEN(0) + 4
assert message(lambda: S.CMSG_LEN(-1)) == 'OverflowError: CMSG_LEN() argument out of range'
assert S.getdefaulttimeout() is None
S.setdefaulttimeout(2.5)
s = S.socket()
assert s.gettimeout() == 2.5 and s.timeout == 2.5
s.close()
S.setdefaulttimeout(None)
assert message(lambda: S.setdefaulttimeout(-1)) == 'ValueError: Timeout value out of range'
assert message(lambda: S.dup(-1)) == 'OSError: [Errno 9] Bad file descriptor'
a, b = S.socketpair()
a.sendmsg([b'ab', b'cd'])
data, ancillary, flags, address = b.recvmsg(10)
assert (data, ancillary, flags, address) == (b'abcd', [], 0, None)
a.sendmsg([b'hello'])
buffers = [bytearray(2), bytearray(10)]
assert b.recvmsg_into(buffers) == (5, [], 0, None)
assert buffers == [bytearray(b'he'), bytearray(b'llo\x00\x00\x00\x00\x00\x00\x00')]
assert message(lambda: a.sendmsg(1)) == 'TypeError: sendmsg() argument 1 must be an iterable'
assert message(lambda: b.recvmsg(-1)) == 'ValueError: negative buffer size in recvmsg()'
assert message(lambda: b.recvmsg(1, -1)) == 'ValueError: invalid ancillary data buffer length'
r, w = S.socketpair()
a.sendmsg([b'x'], [(S.SOL_SOCKET, S.SCM_RIGHTS, r.fileno().to_bytes(4, 'little'))])
data, ancillary, flags, address = b.recvmsg(10, S.CMSG_SPACE(4))
assert data == b'x' and len(ancillary) == 1
level, kind, payload = ancillary[0]
assert (level, kind, len(payload)) == (S.SOL_SOCKET, S.SCM_RIGHTS, 4)
received = int.from_bytes(payload, 'little')
passed = S.socket(fileno=received)
w.send(b'via fd')
assert passed.recv(10) == b'via fd'
for s in (a, b, r, w, passed):
    s.close()
",
    );
}

#[test]
fn unix_domain_stream() {
    execute(
        r"
import _socket as S
import os, tempfile
directory = tempfile.mkdtemp()
path = os.path.join(directory, 'sock')
server = S.socket(S.AF_UNIX, S.SOCK_STREAM)
server.bind(path)
assert server.getsockname() == path
server.listen(1)
client = S.socket(S.AF_UNIX, S.SOCK_STREAM)
client.connect(path)
fd, address = server._accept()
peer = S.socket(fileno=fd)
assert peer.family == S.AF_UNIX
assert client.getpeername() == path
client.sendall(b'unix')
assert peer.recv(4) == b'unix'
long = S.socket(S.AF_UNIX)
try:
    long.bind('a' * 200)
except OSError as error:
    assert str(error) == 'AF_UNIX path too long'
long.close()
for s in (client, peer, server):
    s.close()
os.unlink(path)
os.rmdir(directory)
",
    );
}

#[test]
fn socket_py_selectors_resource_warning_and_audit() {
    execute(
        r#"
import socket, selectors, gc, warnings
a, b = socket.socketpair()
assert isinstance(a, socket.socket) and a.family is socket.AddressFamily.AF_UNIX
assert a.type is socket.SocketKind.SOCK_STREAM
assert repr(a).startswith('<socket.socket fd=')
selector = selectors.DefaultSelector()
a.setblocking(False)
b.setblocking(False)
selector.register(b, selectors.EVENT_READ, 'reader')
assert selector.select(0) == []
a.send(b'select me')
events = selector.select(5)
assert len(events) == 1
key, mask = events[0]
assert key.fileobj is b and key.data == 'reader' and mask == selectors.EVENT_READ
assert b.recv(100) == b'select me'
del events, key
selector.unregister(b)
selector.close()
server = socket.create_server(('127.0.0.1', 0))
port = server.getsockname()[1]
client = socket.create_connection(('127.0.0.1', port), timeout=5)
peer, address = server.accept()
assert address == client.getsockname()
writer = client.makefile('wb')
writer.write(b'line one\nline two\n')
writer.flush()
reader = peer.makefile('rb')
assert reader.readline() == b'line one\n'
assert reader.readline() == b'line two\n'
for f in (writer, reader):
    f.close()
for s in (client, peer, server, a):
    s.close()
copy = b.dup()
assert copy.fileno() != b.fileno() and copy.family == b.family
copy.close()
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter('always')
    descriptor = b.fileno()
    del b
    gc.collect()
assert len(caught) == 1, caught
assert caught[0].category is ResourceWarning
assert str(caught[0].message) == "unclosed <socket.socket fd=%d, family=1, type=1, proto=0>" % descriptor, str(caught[0].message)
events = []
import sys
sys.addaudithook(lambda event, args: events.append((event, args)) if event.startswith('socket.') else None)
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.bind(('127.0.0.1', 0))
s.close()
assert [event for event, args in events] == ['socket.__new__', 'socket.bind'], events
assert events[1][1][1] == ('127.0.0.1', 0)
import socketserver, logging.handlers
"#,
    );
}

#[test]
fn asyncio_run_loopback_echo() {
    execute_deep(
        r"
import asyncio
async def handle(reader, writer):
    data = await reader.readline()
    writer.write(data.upper())
    await writer.drain()
    writer.close()
    await writer.wait_closed()
async def main():
    await asyncio.sleep(0)
    server = await asyncio.start_server(handle, '127.0.0.1', 0)
    port = server.sockets[0].getsockname()[1]
    reader, writer = await asyncio.open_connection('127.0.0.1', port)
    writer.write(b'echo me\n')
    await writer.drain()
    reply = await reader.readline()
    writer.close()
    await writer.wait_closed()
    server.close()
    await server.wait_closed()
    return reply
assert asyncio.run(main()) == b'ECHO ME\n'
",
    );
}
