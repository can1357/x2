//! Resource finalization, warning sources, and outer-before-inner I/O teardown.
//!
//! Budget by design: four Match interpreters, one shared across all collection
//! cases and three shutdown programs. Normal GC only, including stdlib imports;
//! verification is enabled, with at most eight explicit collections per poll.

mod support;

use objects::{Gc, dict, intern, string};
use std::sync::atomic::{AtomicU64, Ordering};
use vm::{VmThread, call, function, program};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Directory(std::path::PathBuf);
impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "x2-io-finalizers-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).expect("test directory");
        Self(path)
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn interpreter() -> Box<vm::Interpreter> {
    let mut config = support::config(vm::Driver::Match, false, false);
    config.gc_verify = true;
    config.gc_stress = false;
    let mut interp = support::start(config);
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    interp
}

fn run(vm: &mut VmThread, source: &str, directory: &Directory) {
    let unit = support::compile(vm, source, "<io finalizers>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let dictionary = Gc::<dict::Dict>::exact(globals).expect("dict");
    for (name, value) in [
        ("__name__", "__main__"),
        ("root", directory.0.to_str().expect("UTF-8 path")),
    ] {
        let name = intern::intern_static(&mut vm.rt, name).expect("key");
        let value = string::from_str(&mut vm.rt, value).expect("value");
        dict::setitem(&mut vm.rt, dictionary, name, value).expect("global");
    }
    let function = function::new(vm, code, globals, vm.builtins()).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn resource_finalizers_warn_flush_close_and_ignore_detached_streams() {
    let directory = Directory::new();
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import _io
import gc
import posix
import sys
import warnings

# Cycles force finalization at collect, and scalar metadata keeps no resources
# alive. Outer-first cyclic teardown is intentional here: CPython 3.14.6 can
# finalize raw referents first in cycles, unlike its acyclic-drop ordering.
was_enabled = gc.isenabled()
gc.disable()
events = []
errors = []
old_hook = sys.unraisablehook
sys.unraisablehook = errors.append
context = warnings.catch_warnings(record=True)
caught = context.__enter__()
warnings.simplefilter('always', ResourceWarning)
def record_warning(message):
    caught.append(message)
    events.append(('warning', id(message.source)))
warnings._showwarnmsg_impl = record_warning

class Raw(_io.FileIO):
    def close(self):
        events.append(('raw-close', self.closed))
        return super().close()
class Writer(_io.BufferedWriter):
    def flush(self):
        events.append(('buffer-flush', self._finalizing))
        return super().flush()
    def close(self):
        events.append(('buffer-close', self._finalizing))
        return super().close()
class Text(_io.TextIOWrapper):
    def flush(self):
        events.append(('text-flush', self._finalizing))
        return super().flush()
    def close(self):
        events.append(('text-close', self._finalizing))
        return super().close()

def drop_resource(name, kind, class_=None):
    raw = Raw(root + '/' + name, 'w+')
    stream = raw
    if kind == 'buffer':
        stream = Writer(raw, 32)
    elif kind == 'random':
        stream = _io.BufferedRandom(raw, 32)
    elif kind == 'text':
        stream = Text(Writer(raw, 32), encoding='utf-8')
    elif class_ is not None:
        stream = class_(raw, 32)
    stream.write('pending' if kind == 'text' else b'pending')
    stream.cycle = stream
    return stream.fileno(), id(stream), repr(stream), repr(raw)

def fd_closed(fd):
    try:
        posix.fstat(fd)
    except OSError as error:
        assert error.errno == 9, error
        return True
    return False

def collect_until(predicate):
    for attempt in range(8):
        collect_line = sys._getframe().f_lineno + 1
        gc.collect()
        if predicate():
            return collect_line
    raise AssertionError(('finalizer queue did not drain', events, len(caught), len(errors)))

def drain():
    # Two more cycles detect duplicate callbacks from already-queued inner layers.
    gc.collect()
    gc.collect()

for kind in ('file', 'buffer', 'random', 'text'):
    caught.clear()
    events.clear()
    fd, source_id, representation, raw_representation = drop_resource(kind, kind)
    collect_line = collect_until(lambda: fd_closed(fd))
    assert len(caught) == 1, (kind, caught)
    warning = caught[0]
    assert warning.category is ResourceWarning
    assert id(warning.source) == source_id, (kind, warning.source)
    assert str(warning.message) == 'unclosed file ' + representation
    assert warning.filename == '<io finalizers>', (kind, warning.filename)
    assert warning.lineno == collect_line, (kind, warning.lineno, collect_line)
    assert warning.source.closed is True
    assert events[0] == ('warning', source_id), events
    assert [event for event in events if event[0] == 'raw-close'] == [('raw-close', False)], events
    if kind == 'buffer':
        assert ('buffer-close', True) in events and ('buffer-flush', True) in events, events
    elif kind == 'text':
        assert ('text-close', True) in events and ('text-flush', True) in events, events
        assert events.index(('text-close', True)) < events.index(('buffer-close', False)), events
        assert events.index(('text-flush', True)) < events.index(('buffer-close', False)), events
    drain()
    assert len(caught) == 1 and not errors, (kind, caught, errors)
    del warning

# Error filtering changes reporting, never ownership or flushing. CPython's
# error context names the raw FileIO, even when the warning source is outer.
for kind in ('file', 'buffer', 'text'):
    caught.clear()
    events.clear()
    errors.clear()
    warnings.simplefilter('error', ResourceWarning)
    fd, source_id, representation, raw_representation = drop_resource('error-' + kind, kind)
    collect_until(lambda: fd_closed(fd) and len(errors) == 1)
    assert not caught
    error = errors[0]
    assert error.exc_type is ResourceWarning
    assert error.object is None
    assert error.err_msg == 'Exception ignored while finalizing file ' + raw_representation, (kind, error.err_msg)
    assert str(error.exc_value) == 'unclosed file ' + representation
    assert [event for event in events if event[0] == 'raw-close'] == [('raw-close', False)], events
    drain()
    assert len(errors) == 1, (kind, errors)
    del error
warnings.simplefilter('always', ResourceWarning)
errors.clear()
caught.clear()
events.clear()

# Explicit close is idempotent under subsequent automatic finalization.
def drop_closed():
    stream = Text(Writer(Raw(root + '/closed', 'w'), 32), encoding='utf-8')
    stream.write('closed')
    stream.close()
    stream.cycle = stream
    return stream.fileno() if not stream.closed else None
drop_closed()
drain()
assert not caught and not errors, (caught, errors)
assert [event for event in events if event[0] == 'raw-close'] == [('raw-close', False)]

# Detaching releases ownership. Keep the returned layer live through collection
# so a warning from its own eventual teardown cannot hide an erroneous close.
def drop_detached(kind):
    raw = Raw(root + '/detached-' + kind, 'w+')
    stream = Writer(raw, 32)
    if kind == 'text':
        stream = Text(stream, encoding='utf-8')
    stream.write('detached' if kind == 'text' else b'detached')
    remaining = stream.detach()
    stream.cycle = stream
    return remaining
for kind in ('buffer', 'text'):
    events.clear()
    remaining = drop_detached(kind)
    drain()
    assert remaining.closed is False
    assert not caught and not errors, (kind, caught, errors)
    assert not [event for event in events if event[0] == 'raw-close'], events
    remaining.close()
    del remaining
    drain()
    assert not caught and not errors

class Delegating(Writer):
    def __del__(self):
        events.append(('subclass-del', self.closed))
        super().__del__()
events.clear()
fd, source_id, representation, raw_representation = drop_resource('subclass', 'subclass', Delegating)
collect_until(lambda: fd_closed(fd))
assert len(caught) == 1 and id(caught[0].source) == source_id
assert events[0] == ('subclass-del', False), events
assert events[1] == ('warning', source_id), events
drain()
assert len([event for event in events if event[0] == 'subclass-del']) == 1
assert not errors
caught.clear()
events.clear()

# Pair destruction differs from pair.close(): reader before writer, with each
# inner buffer as its own warning source (CPython 3.14.6 acyclic-drop probe;
# the runtime deliberately preserves that order for cycles as well).
def drop_pair():
    reader = Raw(root + '/pair-reader', 'w+')
    writer = Raw(root + '/pair-writer', 'w')
    pair = _io.BufferedRWPair(reader, writer, 32)
    pair.write(b'pair pending')
    pair.cycle = pair
    return reader.fileno(), writer.fileno()
reader_fd, writer_fd = drop_pair()
collect_until(lambda: fd_closed(reader_fd) and fd_closed(writer_fd))
assert len(caught) == 2, caught
assert type(caught[0].source) is _io.BufferedReader
assert type(caught[1].source) is _io.BufferedWriter
assert str(caught[0].message) == 'unclosed file ' + repr(caught[0].source)
assert str(caught[1].message) == 'unclosed file ' + repr(caught[1].source)
assert [event[0] for event in events] == ['warning', 'raw-close', 'warning', 'raw-close'], events
drain()
assert len(caught) == 2 and not errors
caught.clear()

# Explicit Pair.__del__ is close-like: silent, writer before reader. The GC
# path above instead finalizes reader before writer with two inner warnings.
class ManualRaw(Raw):
    def close(self):
        events.append(('pair-close', self.tag))
        return super().close()
def drop_manually_finalized_pair():
    reader = ManualRaw(root + '/manual-reader', 'w+')
    reader.tag = 'reader'
    writer = ManualRaw(root + '/manual-writer', 'w')
    writer.tag = 'writer'
    pair = _io.BufferedRWPair(reader, writer, 32)
    pair.write(b'manual pending')
    reader_fd, writer_fd = reader.fileno(), writer.fileno()
    pair.__del__()
    assert pair.closed is True
    assert fd_closed(reader_fd) and fd_closed(writer_fd)
    pair.cycle = pair
events.clear()
drop_manually_finalized_pair()
assert not caught and not errors, (caught, errors)
assert [event for event in events if event[0] == 'pair-close'] == [
    ('pair-close', 'writer'), ('pair-close', 'reader')
], events
drain()
assert not caught and not errors, (caught, errors)
assert len([event for event in events if event[0] == 'pair-close']) == 2, events

# Failed initialization and detached payloads must not call panic-prone accessors.
partial_pair = _io.BufferedRWPair.__new__(_io.BufferedRWPair)
assert partial_pair.__del__() is None
del partial_pair
def drop_partial():
    for class_ in (_io.FileIO, _io.BufferedReader, _io.BufferedWriter,
                   _io.BufferedRandom, _io.TextIOWrapper, _io.BufferedRWPair):
        stream = class_.__new__(class_)
        stream.cycle = stream
drop_partial()
drain()
assert not caught and not errors, (caught, errors)

# Exact in-memory streams have no finalizer, as CPython's deallocation of one calls no
# `close` (not even one set on the instance); a subclass's `close` still runs.
class Memory(_io.StringIO):
    def close(self):
        events.append(('memory-close', self.closed))
        return super().close()
def drop_memory():
    stream = Memory('text')
    stream.cycle = stream
    for class_ in (_io.StringIO, _io.BytesIO):
        stream = class_()
        stream.close = lambda: events.append('instance-close')
events.clear()
drop_memory()
collect_until(lambda: events)
drain()
assert events == [('memory-close', False)], events
assert not caught and not errors, (caught, errors)

context.__exit__(None, None, None)
sys.unraisablehook = old_hook
if was_enabled:
    gc.enable()
",
        &directory,
    );
    for name in [
        "file",
        "buffer",
        "random",
        "text",
        "error-file",
        "error-buffer",
        "error-text",
        "subclass",
    ] {
        assert_eq!(
            std::fs::read(directory.0.join(name)).expect("flushed file"),
            b"pending"
        );
    }
    assert_eq!(
        std::fs::read(directory.0.join("pair-writer")).expect("pair output"),
        b"pair pending"
    );
    assert_eq!(
        std::fs::read(directory.0.join("manual-writer")).expect("manual pair output"),
        b"manual pending"
    );
    assert_eq!(
        std::fs::read(directory.0.join("closed")).expect("closed output"),
        b"closed"
    );
    for kind in ["buffer", "text"] {
        assert_eq!(
            std::fs::read(directory.0.join(format!("detached-{kind}"))).expect("detached output"),
            b"detached"
        );
    }
}

#[test]
fn shutdown_resource_warning_filters_and_no_frame_attribution() {
    let directory = Directory::new();
    for (label, filter, expected) in [
        ("silent", "", 0usize),
        (
            "default",
            "warnings.simplefilter('default', ResourceWarning)\n",
            1,
        ),
    ] {
        let path = directory.0.join(label);
        let script = directory.0.join(format!("{label}.py"));
        let source = format!(
            "import warnings\nimport _io\nrecords = []\nwarnings._showwarnmsg_impl = records.append\n{filter}live_file = _io.FileIO({:?}, 'w')\nlive_file.write(b'exit')\n",
            path.to_str().expect("UTF-8 path")
        );
        std::fs::write(&script, source).expect("shutdown script");
        let mut interp = interpreter();
        let vm = interp.main_context_mut();
        assert_eq!(
            program::run_file(vm, script.to_str().expect("UTF-8 script")),
            0
        );
        let name = intern::intern_static(&mut vm.rt, "__main__").expect("main key");
        let modules = Gc::<dict::Dict>::exact(vm.modules()).expect("module registry");
        let main = dict::getitem(&mut vm.rt, modules, name).expect("main module");
        let key = intern::intern_static(&mut vm.rt, "records").expect("records key");
        let records = objects::attribute::getattr(&mut vm.rt, main, key).expect("warning records");
        let records_list = Gc::<objects::list::List>::downcast(records).expect("warning list");
        assert_eq!(
            objects::list::len(records_list),
            expected,
            "{label} warning count"
        );
        if expected != 0 {
            let record =
                objects::container::getitem(&mut vm.rt, records, abi::Value::int(0).expect("zero"))
                    .expect("warning record");
            let field = intern::intern_static(&mut vm.rt, "filename").expect("warning field");
            let value =
                objects::attribute::getattr(&mut vm.rt, record, field).expect("warning field");
            assert_eq!(support::text(value), "<sys>", "{label} warning attribution");
            let field = intern::intern_static(&mut vm.rt, "lineno").expect("lineno key");
            let line =
                objects::attribute::getattr(&mut vm.rt, record, field).expect("warning line");
            assert_eq!(objects::int::to_i64(line), Some(0), "{label} warning line");
        }
        assert_eq!(std::fs::read(path).expect("finalized file"), b"exit");
    }
}

#[test]
fn shutdown_finalizer_can_print_before_the_last_stream_flush() {
    let directory = Directory::new();
    let output = directory.0.join("shutdown-output");
    let late_output = directory.0.join("atexit-output");
    let late_error = directory.0.join("atexit-error");
    let late_input = directory.0.join("atexit-input");
    let script = directory.0.join("shutdown.py");
    let source = format!(
        "import sys\nimport _io\nimport atexit\nsys.stdout = _io.open({:?}, 'w', encoding='utf-8')\nclass Final:\n    def __init__(self):\n        self.output = sys.stdout\n    def __del__(self):\n        assert not self.output.closed, 'finalizer output already closed'\n        assert not sys.stdin.closed, 'finalizer stdin already closed'\n        assert not sys.stderr.closed, 'finalizer stderr already closed'\n        print('finalizer')\n        print('finalizer-error', file=sys.stderr)\nlast = Final()\nprint('body')\ndef redirect_at_exit():\n    sys.stdout = _io.open({:?}, 'w', encoding='utf-8')\n    sys.stderr = _io.open({:?}, 'w', encoding='utf-8')\n    sys.stdin = _io.open({:?}, 'w+', encoding='utf-8')\n    last.output = sys.stdout\n    print('atexit')\n    sys.stderr.write('atexit-error\\n')\natexit.register(redirect_at_exit)\n",
        output.to_str().expect("UTF-8 output path"),
        late_output.to_str().expect("UTF-8 late stdout path"),
        late_error.to_str().expect("UTF-8 late stderr path"),
        late_input.to_str().expect("UTF-8 late stdin path"),
    );
    std::fs::write(&script, source).expect("shutdown script");
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    assert_eq!(
        program::run_file(vm, script.to_str().expect("UTF-8 script path")),
        0
    );
    assert_eq!(std::fs::read(output).expect("shutdown output"), b"body\n");
    assert_eq!(
        std::fs::read(late_output).expect("atexit stdout"),
        b"atexit\nfinalizer\n"
    );
    assert_eq!(
        std::fs::read(late_error).expect("atexit stderr"),
        b"atexit-error\nfinalizer-error\n"
    );
}
