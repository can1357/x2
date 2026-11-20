//! GIL releases around blocking native calls (docs/design/threads.md §5): threads blocked in
//! `time.sleep`, `posix.read` or a buffered stream's lock let the others run; expectations
//! from CPython 3.15.2.

#[path = "../../vm/tests/support/mod.rs"]
mod support;

use std::sync::{Mutex, PoisonError};

use abi::Value;
use objects::{Gc, call, dict, intern, string};

// Installing builtins claims the process-global signal bridge; one interpreter at a time.
static PROCESS_SIGNALS: Mutex<()> = Mutex::new(());

fn execute(source: &str) {
    let _process_signals = PROCESS_SIGNALS
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let key = intern::intern_static(&mut vm.rt, "exec").expect("exec name");
    let builtins = Gc::<dict::Dict>::exact(vm.builtins()).expect("builtins namespace");
    let exec = dict::getitem(&mut vm.rt, builtins, key).expect("exec builtin");
    let source = string::from_str(&mut vm.rt, source).expect("Python source");
    let namespace = dict::new(&mut vm.rt).expect("globals");
    call::call(&mut vm.rt, exec, &[source, namespace], Value::NONE)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn sleeping_threads_sleep_at_the_same_time() {
    execute(
        r"
import _thread, time
starts, ends = [], []
def sleeper():
    starts.append(time.monotonic())
    time.sleep(0.3)
    ends.append(time.monotonic())
began = time.monotonic()
handles = [_thread.start_joinable_thread(sleeper) for _ in range(4)]
for handle in handles:
    handle.join()
assert max(starts) < min(ends), (starts, ends)
assert time.monotonic() - began < 0.9, time.monotonic() - began
",
    );
}

#[test]
fn a_thread_blocked_in_read_lets_the_writer_run() {
    execute(
        r"
import _thread, posix, time
r, w = posix.pipe()
got = []
def reader():
    while chunk := posix.read(r, 3):
        got.append(chunk)
handle = _thread.start_joinable_thread(reader)
time.sleep(0.05)
for part in (b'abc', b'def', b'gh'):
    assert posix.write(w, part) == len(part)
    time.sleep(0.01)
posix.close(w)
handle.join()
posix.close(r)
assert b''.join(got) == b'abcdefgh', got
",
    );
}

#[test]
fn buffered_streams_serialize_threads_and_refuse_reentry() {
    execute(
        r"
import _io, _thread, posix, time
r, w = posix.pipe()
stream = _io.open(r, 'rb')
records = []
handles = [_thread.start_joinable_thread(lambda: records.append(stream.read(4)))
           for _ in range(3)]
time.sleep(0.05)
assert posix.write(w, b'one\ntwo\nsix\n') == 12
for handle in handles:
    handle.join()
stream.close()
posix.close(w)
assert sorted(records) == [b'one\n', b'six\n', b'two\n'], records

class Raw(_io._RawIOBase):
    def readable(self):
        return True
    def readinto(self, buffer):
        return buffered.read(1)
buffered = _io.BufferedReader(Raw())
try:
    buffered.read(1)
except RuntimeError as error:
    assert str(error).startswith('reentrant call inside <_io.BufferedReader'), error
else:
    raise AssertionError('no RuntimeError')
",
    );
}

#[test]
fn dropped_codec_objects_free_their_native_memory() {
    // Each compressor holds hundreds of kilobytes (zlib, zstd) to megabytes (bz2) inside the
    // C library; that memory is charged to the collector, so a loop that drops thousands of
    // them stays bounded instead of growing by gigabytes (CPython frees each one at once).
    execute(
        r"
import _bz2, resource, sys, zlib
scale = 1 if sys.platform == 'darwin' else 1024
def peak():
    return resource.getrusage(resource.RUSAGE_SELF).ru_maxrss * scale
def bounded(make, count):
    before = peak()
    for index in range(count):
        c = make()
        c.compress(b'abc')
        c.flush()
        if index % 200 == 0:
            # Stop at the first sign of growth rather than allocating gigabytes.
            assert peak() - before < 300 << 20, (make, index, peak() - before)
    assert peak() - before < 300 << 20, (make, peak() - before)
bounded(zlib.compressobj, 4000)
bounded(lambda: _bz2.BZ2Compressor(1), 1000)
try:
    import _zstd
except ImportError:
    _zstd = None
if _zstd is not None:
    bounded(_zstd.ZstdCompressor, 3000)
",
    );
}
