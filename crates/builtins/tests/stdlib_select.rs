//! `select` against CPython 3.15.2: every expected value and message below was checked
//! by running the same program under the oracle interpreter.

#[path = "../../vm/tests/support/mod.rs"]
mod support;

use std::sync::{Mutex, PoisonError};

use abi::Value;
use objects::{Gc, call, dict, intern, string};

// Installing builtins claims the process-global signal bridge, and `_socket` keeps a
// process-wide default timeout: serialize every VM's lifetime.
static PROCESS: Mutex<()> = Mutex::new(());

// Budget by design: two serialized Match/non-reentry interpreters; only the small
// native poll program stresses GC.
fn execute(source: &str) {
    execute_configured(source, support::config(vm::Driver::Match, false, false));
}

fn execute_configured(source: &str, config: vm::VmConfig) {
    let _process = PROCESS.lock().unwrap_or_else(PoisonError::into_inner);
    let mut interp = support::start(config);
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm::import::register_native(vm, "_socket", builtins::stdlib::socket::init);
    vm::import::register_native(vm, "select", builtins::stdlib::select::init);
    let key = intern::intern_static(&mut vm.rt, "exec").expect("exec name");
    let builtins = Gc::<dict::Dict>::exact(vm.builtins()).expect("builtins namespace");
    let exec = dict::getitem(&mut vm.rt, builtins, key).expect("exec builtin");
    let source = string::from_str(&mut vm.rt, source).expect("Python source");
    let namespace = dict::new(&mut vm.rt).expect("globals");
    call::call(&mut vm.rt, exec, &[source, namespace], Value::NONE)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn poll_and_select_under_gc_stress() {
    execute_configured(
        r"
import select, posix
read_fd, write_fd = posix.pipe()
poller = select.poll()
poller.register(read_fd)
poller.register(write_fd, select.POLLOUT)
posix.write(write_fd, b'x')
ready = dict(poller.poll(0))
assert ready[read_fd] & select.POLLIN and ready[write_fd] == select.POLLOUT
assert select.select([read_fd], [write_fd], [], 0) == ([read_fd], [write_fd], [])
posix.close(read_fd)
posix.close(write_fd)
",
        support::config(vm::Driver::Match, false, true),
    );
}

#[test]
fn select_poll_kqueue_epoll() {
    execute(
        r#"
import select, os
read_fd, write_fd = os.pipe()
assert select.select([read_fd], [write_fd], [], 0) == ([], [write_fd], [])
os.write(write_fd, b'x')
class Wrapper:
    def __init__(self, fd):
        self.fd = fd
    def fileno(self):
        return self.fd
wrapper = Wrapper(read_fd)
assert select.select([wrapper, read_fd], [], [], 0.0)[0] == [wrapper, read_fd]
def message(f):
    try:
        f()
    except Exception as error:
        return type(error).__name__ + ': ' + str(error)
    return 'no error'
assert message(lambda: select.select(1, [], [])) == 'TypeError: arguments 1-3 must be sequences'
assert message(lambda: select.select(['x'], [], [])) == 'TypeError: argument must be an int, or have a fileno() method.'
assert message(lambda: select.select([-1], [], [])) == 'ValueError: file descriptor cannot be a negative integer (-1)'
assert message(lambda: select.select([], [], [], -1)) == 'ValueError: timeout must be non-negative'
assert message(lambda: select.select([], [], [], 'x')) == 'TypeError: timeout must be a real number or None, not str'
assert message(lambda: select.select([5000], [], [], 0)) == 'ValueError: filedescriptor out of range in select()'
assert select.error is OSError
poller = select.poll()
poller.register(read_fd)
poller.register(write_fd, select.POLLOUT)
result = dict(poller.poll(0))
assert result[read_fd] & select.POLLIN and result[write_fd] == select.POLLOUT, result
poller.modify(write_fd, select.POLLIN)
assert [fd for fd, mask in poller.poll(0)] == [read_fd]
poller.unregister(write_fd)
assert message(lambda: poller.unregister(write_fd)) == 'KeyError: %d' % write_fd
assert message(lambda: poller.modify(77, 1)) == 'FileNotFoundError: [Errno 2] No such file or directory'
assert message(lambda: poller.register(read_fd, -1)) == 'ValueError: Cannot convert negative int'
assert message(lambda: poller.poll('x')) == 'TypeError: timeout must be a real number or None, not str'
assert [fd for fd, mask in poller.poll(1.5)] == [read_fd]
assert os.read(read_fd, 1) == b'x'
assert poller.poll(0) == []
if hasattr(select, 'kqueue'):
    queue = select.kqueue()
    assert queue.closed is False and queue.fileno() >= 0
    event = select.kevent(read_fd)
    assert (event.ident, event.filter, event.flags, event.fflags, event.data, event.udata) == (read_fd, select.KQ_FILTER_READ, select.KQ_EV_ADD, 0, 0, 0)
    assert repr(event) == '<select.kevent ident=%d filter=-1 flags=0x1 fflags=0x0 data=0x0 udata=0x0>' % read_fd
    assert event == select.kevent(read_fd) and select.kevent(read_fd) < select.kevent(write_fd)
    assert message(lambda: hash(event)) == "TypeError: unhashable type: 'select.kevent'"
    assert queue.control([event], 0, 0) == []
    assert queue.control(None, 4, 0) == []
    os.write(write_fd, b'yz')
    ready = queue.control(None, 4, 0)
    assert len(ready) == 1 and ready[0].ident == read_fd and ready[0].data == 2
    assert message(lambda: queue.control(None, -1)) == 'ValueError: Length of eventlist must be 0 or positive, got -1'
    assert message(lambda: queue.control(None, 1, -1)) == 'ValueError: timeout must be positive or None'
    assert message(lambda: queue.control(None, 1, 'x')) == 'TypeError: timeout must be a real number or None, not str'
    assert message(lambda: queue.control([1], 1, 0)) == 'TypeError: changelist must be an iterable of select.kevent objects'
    flagged = select.kevent(1, flags=-1)
    assert flagged.flags == 0xffff
    flagged.data = -3
    assert repr(flagged) == '<select.kevent ident=1 filter=-1 flags=0xffff fflags=0x0 data=0xfffffffffffffffd udata=0x0>'
    queue.close()
    assert queue.closed is True
    assert message(lambda: queue.fileno()) == 'ValueError: I/O operation on closed kqueue object'
    assert os.read(read_fd, 2) == b'yz'
if hasattr(select, 'epoll'):
    ep = select.epoll()
    ep.register(read_fd, select.EPOLLIN)
    assert ep.poll(0) == []
    os.write(write_fd, b'q')
    assert ep.poll(1) == [(read_fd, select.EPOLLIN)]
    assert message(lambda: ep.poll(0, 0)) == 'ValueError: maxevents must be greater than 0, got 0'
    ep.unregister(read_fd)
    ep.close()
    assert message(lambda: ep.fileno()) == 'ValueError: I/O operation on closed epoll object'
    assert os.read(read_fd, 1) == b'q'
os.close(read_fd)
os.close(write_fd)
"#,
    );
}
