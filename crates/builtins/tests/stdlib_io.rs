//! CPython 3.14.6 I/O protocols, file factories and shutdown flushing.
//!
//! Budget by design: seven interpreters on Match: one broad stdlib/import case,
//! two native rooting cases and three exit programs without stress,
//! plus one native-only stress case containing
//! fewer than 40 explicit stream/view operations. No driver/step-reenter matrix.

mod support;

use abi::Value;
use objects::{Exc, Gc, MethodDef, NativeFn, PyResult, Rt, attribute, descr, dict, intern, string};
use std::sync::atomic::{AtomicU64, Ordering};
use vm::{VmThread, call, function, program};

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Directory(std::path::PathBuf);
impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "x2-io-{}-{}",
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
    interp
}
fn run(vm: &mut VmThread, source: &str, directory: &Directory) {
    let unit = support::compile(vm, source, "<io test>");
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
fn io_protocols_factories_memory_buffers_and_text_cookies() {
    let directory = Directory::new();
    let mut interp = interpreter(Collection::Normal);
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"def _describe(value):
    try:
        return repr(value)
    except Exception as error:
        return '<repr raised ' + type(error).__name__ + ': ' + str(error) + '>'

def _expect(label, actual, expected, relation):
    if relation == '==':
        passed = actual == expected
    elif relation == 'is':
        passed = actual is expected
    elif relation == 'is not':
        passed = actual is not expected
    elif relation == 'in':
        passed = actual in expected
    elif relation == 'not in':
        passed = actual not in expected
    elif relation == 'truth':
        passed = bool(actual) is expected
    else:
        raise AssertionError('unknown assertion relation: ' + relation)
    assert passed, label + ': actual=' + _describe(actual) + '; expected ' + relation + ' ' + _describe(expected)
    return True
import sys
_expect("fixture L3: '_io' not in sys.modules", '_io', sys.modules, 'not in')
stdout_type = type(sys.stdout)
stdout_buffer_type = type(sys.stdout.buffer)
import _io
import io
import builtins
import posix
_actual_1 = type(sys.stdout)
_actual_2 = stdout_type
_expect('fixture L10: type(sys.stdout) is stdout_type is _io.TextIOWrapper', _actual_1, _actual_2, 'is')
_actual_3 = _io.TextIOWrapper
_expect('fixture L10: type(sys.stdout) is stdout_type is _io.TextIOWrapper', _actual_2, _actual_3, 'is')
_expect('fixture L11: type(sys.stdout.buffer) is stdout_buffer_type', type(sys.stdout.buffer), stdout_buffer_type, 'is')
_actual_4 = _io.open
_actual_5 = builtins.open
_expect('fixture L12: _io.open is builtins.open is io.open', _actual_4, _actual_5, 'is')
_actual_6 = io.open
_expect('fixture L12: _io.open is builtins.open is io.open', _actual_5, _actual_6, 'is')
_expect('fixture L13: _io.DEFAULT_BUFFER_SIZE == 131072', _io.DEFAULT_BUFFER_SIZE, 131072, '==')
_expect('fixture L14: issubclass(_io.UnsupportedOperation, OSError)', issubclass(_io.UnsupportedOperation, OSError), True, 'truth')
_expect('fixture L15: issubclass(_io.UnsupportedOperation, ValueError)', issubclass(_io.UnsupportedOperation, ValueError), True, 'truth')
_expect('fixture L16: _io.BlockingIOError is BlockingIOError', _io.BlockingIOError, BlockingIOError, 'is')
for class_ in [_io.FileIO, _io.BytesIO, _io.StringIO]:
    try:
        _unexpected_result = _io._IOBase.__new__(class_)
    except TypeError:
        pass
    else:
        raise AssertionError('unsafe native stream allocation accepted; statement=_io._IOBase.__new__(class_); actual=' + _describe(_unexpected_result))
uninitialized = _io.TextIOWrapper.__new__(_io.TextIOWrapper)
try:
    actual = uninitialized.read()
except ValueError as error:
    _expect("fixture L24: str(error) == 'I/O operation on uninitialized object'", str(error), 'I/O operation on uninitialized object', '==')
else:
    raise AssertionError(f'uninitialized.read(): actual={actual!r}; expected ValueError')
try:
    actual = repr(uninitialized)
except ValueError as error:
    _expect("fixture L28: str(error) == 'I/O operation on uninitialized object'", str(error), 'I/O operation on uninitialized object', '==')
else:
    raise AssertionError(f'repr(uninitialized): actual={actual!r}; expected ValueError')
_expect('fixture L32: uninitialized.closed is True', uninitialized.closed, True, 'is')
try:
    actual = uninitialized.buffer
except ValueError as error:
    _expect("fixture L34: str(error) == 'I/O operation on uninitialized object'", str(error), 'I/O operation on uninitialized object', '==')
else:
    raise AssertionError(f'uninitialized.buffer: actual={actual!r}; expected ValueError')
_expect('fixture L35: uninitialized.encoding is None', uninitialized.encoding, None, 'is')
_expect('fixture L36: isinstance(_io.BytesIO(), io.BufferedIOBase)', isinstance(_io.BytesIO(), io.BufferedIOBase), True, 'truth')
_expect('fixture L37: isinstance(_io.StringIO(), io.TextIOBase)', isinstance(_io.StringIO(), io.TextIOBase), True, 'truth')
_expect('fixture L38: _io.text_encoding(3) == 3', _io.text_encoding(3), 3, '==')
_expect("fixture L39: _io.text_encoding(None) in ('locale', 'utf-8')", _io.text_encoding(None), ('locale', 'utf-8'), 'in')
base = _io._IOBase()
base.note = 'dictionary'
_expect("fixture L42: base.__dict__['note'] == 'dictionary'", base.__dict__['note'], 'dictionary', '==')
_expect('fixture L43: not base.closed and (not base.readable()) and (not base.writable()) and (not base.seekable()) [not base.closed]', base.closed, False, 'truth')
_expect('fixture L43: not base.closed and (not base.readable()) and (not base.writable()) and (not base.seekable()) [not base.readable()]', base.readable(), False, 'truth')
_expect('fixture L43: not base.closed and (not base.readable()) and (not base.writable()) and (not base.seekable()) [not base.writable()]', base.writable(), False, 'truth')
_expect('fixture L43: not base.closed and (not base.readable()) and (not base.writable()) and (not base.seekable()) [not base.seekable()]', base.seekable(), False, 'truth')
base.close()
base.close()
_expect('fixture L46: base.closed', base.closed, True, 'truth')
try:
    _unexpected_result = base.flush()
except ValueError as error:
    _expect("fixture L50: str(error) == 'I/O operation on closed file.'", str(error), 'I/O operation on closed file.', '==')
else:
    raise AssertionError('closed base flush succeeded; statement=base.flush(); actual=' + _describe(_unexpected_result))

class Raw(_io._RawIOBase):

    def __init__(self):
        self.data = b'ab\ncd'

    def readable(self):
        return True

    def readinto(self, output):
        part = self.data[:len(output)]
        output[:len(part)] = part
        self.data = self.data[len(part):]
        return len(part)
raw = Raw()
_expect("fixture L62: raw.read(2) == b'ab'", raw.read(2), b'ab', '==')
_expect("fixture L63: raw.readall() == b'\\ncd'", raw.readall(), b'\ncd', '==')
_expect("fixture L64: raw.read() == b''", raw.read(), b'', '==')
raw.close()

class Shrink(_io._RawIOBase):

    def readinto(self, output):
        output.clear()
        return 1
_expect("fixture L70: Shrink().read(2) == b'\\x00'", Shrink().read(2), b'\x00', '==')

class BytesSubclass(_io.BytesIO):
    pass

class FileSubclass(_io.FileIO):

    def __init__(self):
        pass
binary_subclass = BytesSubclass(b'abc')
try:
    binary_subclass.__class__ = FileSubclass
except TypeError:
    pass
else:
    raise AssertionError('distinct native payload layouts were reassigned; statement=binary_subclass.__class__ = FileSubclass; actual=' + _describe(binary_subclass.__class__))
_expect("fixture L79: binary_subclass.read() == b'abc'", binary_subclass.read(), b'abc', '==')
binary_subclass.close()
b = _io.BytesIO(b'abc')
view = b.getbuffer()
view[0] = ord('X')
_expect("fixture L84: b.getvalue() == b'Xbc'", b.getvalue(), b'Xbc', '==')
try:
    _unexpected_result = b.write(b'longer')
except BufferError as error:
    _expect("fixture L88: str(error) == 'Existing exports of data: object cannot be re-sized'", str(error), 'Existing exports of data: object cannot be re-sized', '==')
else:
    raise AssertionError("exported BytesIO resized; statement=b.write(b'longer'); actual=" + _describe(_unexpected_result))
try:
    _unexpected_result = b.close()
except BufferError:
    pass
else:
    raise AssertionError('exported BytesIO closed; statement=b.close(); actual=' + _describe(_unexpected_result))
view.release()
b.seek(5)
_expect("fixture L99: b.write(b'z') == 1", b.write(b'z'), 1, '==')
_expect("fixture L100: b.getvalue() == b'Xbc\\x00\\x00z'", b.getvalue(), b'Xbc\x00\x00z', '==')
b.seek(0)
output = bytearray(2)
_expect("fixture L103: b.readinto(output) == 2 and output == b'Xb' [b.readinto(output) == 2]", b.readinto(output), 2, '==')
_expect("fixture L103: b.readinto(output) == 2 and output == b'Xb' [output == b'Xb']", output, b'Xb', '==')
_expect('fixture L104: b.truncate(3) == 3', b.truncate(3), 3, '==')
_expect("fixture L105: b.getvalue() == b'Xbc'", b.getvalue(), b'Xbc', '==')
b.close()
for operation in [b.getvalue, b.tell, b.read]:
    try:
        _unexpected_result = operation()
    except ValueError:
        pass
    else:
        raise AssertionError('closed BytesIO operation succeeded; statement=operation(); actual=' + _describe(_unexpected_result))
s = _io.StringIO('a\r\nb\rc\n', newline=None)
_expect("fixture L112: s.getvalue() == 'a\\nb\\nc\\n'", s.getvalue(), 'a\nb\nc\n', '==')
_expect("fixture L113: s.newlines == ('\\r', '\\n', '\\r\\n')", s.newlines, ('\r', '\n', '\r\n'), '==')
_expect("fixture L114: list(s) == ['a\\n', 'b\\n', 'c\\n']", list(s), ['a\n', 'b\n', 'c\n'], '==')
s.seek(8)
s.write('β')
_expect("fixture L117: s.getvalue() == 'a\\nb\\nc\\n\\x00\\x00β'", s.getvalue(), 'a\nb\nc\n\x00\x00β', '==')
s.close()
s = _io.StringIO('a\r\nb\rc\n', newline='')
_expect("fixture L120: list(s) == ['a\\r\\n', 'b\\r', 'c\\n']", list(s), ['a\r\n', 'b\r', 'c\n'], '==')
reader = _io.BufferedReader(_io.BytesIO(b'abcdef'), 4)
_expect("fixture L122: reader.peek(3) == b'abcd'", reader.peek(3), b'abcd', '==')
_expect("fixture L123: reader.read(2) == b'ab' and reader.tell() == 2 [reader.read(2) == b'ab']", reader.read(2), b'ab', '==')
_expect("fixture L123: reader.read(2) == b'ab' and reader.tell() == 2 [reader.tell() == 2]", reader.tell(), 2, '==')
_expect('fixture L124: reader.seek(-1, 1) == 1', reader.seek(-1, 1), 1, '==')
_expect("fixture L125: reader.read1(5) == b'bcd'", reader.read1(5), b'bcd', '==')
reader.seek(0)
output = bytearray(2)
_expect("fixture L128: reader.readinto(output) == 2 and output == b'ab' [reader.readinto(output) == 2]", reader.readinto(output), 2, '==')
_expect("fixture L128: reader.readinto(output) == 2 and output == b'ab' [output == b'ab']", output, b'ab', '==')
_expect('fixture L129: reader.tell() == 2', reader.tell(), 2, '==')
reader.flush()
_expect('fixture L131: reader.raw.tell() == 4', reader.raw.tell(), 4, '==')
_expect("fixture L132: reader.peek(1) == b'cd'", reader.peek(1), b'cd', '==')
raw = reader.detach()
_expect('fixture L134: raw.tell() == 4', raw.tell(), 4, '==')
try:
    _unexpected_result = reader.read()
except ValueError:
    pass
else:
    raise AssertionError('detached reader read succeeded; statement=reader.read(); actual=' + _describe(_unexpected_result))
raw.close()
raw = _io.BytesIO()
writer = _io.BufferedWriter(raw, 4)
_expect("fixture L141: writer.write(b'ab') == 2", writer.write(b'ab'), 2, '==')
_expect("fixture L142: raw.getvalue() == b''", raw.getvalue(), b'', '==')
_expect("fixture L143: writer.write(b'cdef') == 4", writer.write(b'cdef'), 4, '==')
writer.flush()
_expect("fixture L145: raw.getvalue() == b'abcdef' and writer.tell() == 6 [raw.getvalue() == b'abcdef']", raw.getvalue(), b'abcdef', '==')
_expect("fixture L145: raw.getvalue() == b'abcdef' and writer.tell() == 6 [writer.tell() == 6]", writer.tell(), 6, '==')
writer.seek(2)
writer.write(b'X')
writer.flush()
_expect("fixture L149: raw.getvalue() == b'abXdef'", raw.getvalue(), b'abXdef', '==')
writer.close()
_expect('fixture L151: raw.closed', raw.closed, True, 'truth')
raw = _io.BytesIO(b'012345')
random = _io.BufferedRandom(raw, 3)
_expect("fixture L154: random.read(2) == b'01'", random.read(2), b'01', '==')
_expect("fixture L155: random.write(b'XY') == 2", random.write(b'XY'), 2, '==')
random.seek(0)
_expect("fixture L157: random.read() == b'01XY45'", random.read(), b'01XY45', '==')
random.close()
read_raw, write_raw = (_io.BytesIO(b'line\n'), _io.BytesIO())
pair = _io.BufferedRWPair(read_raw, write_raw, 3)
_expect("fixture L161: pair.readline() == b'line\\n'", pair.readline(), b'line\n', '==')
pair.write(b'output')
pair.flush()
_expect("fixture L164: write_raw.getvalue() == b'output'", write_raw.getvalue(), b'output', '==')
pair.close()
_expect('fixture L166: read_raw.closed and write_raw.closed [read_raw.closed]', read_raw.closed, True, 'truth')
_expect('fixture L166: read_raw.closed and write_raw.closed [write_raw.closed]', write_raw.closed, True, 'truth')

class WouldBlock(_io._RawIOBase):

    def readable(self):
        return True

    def writable(self):
        return True

    def readinto(self, output):
        return None

    def write(self, data):
        return None
reader = _io.BufferedReader(WouldBlock(), 4)
_expect('fixture L173: reader.read(1) is None', reader.read(1), None, 'is')
reader.close()
raw = WouldBlock()
writer = _io.BufferedWriter(raw, 4)
_expect("fixture L177: writer.write(b'xy') == 2", writer.write(b'xy'), 2, '==')
for operation in [writer.flush, writer.close]:
    try:
        _unexpected_result = operation()
    except BlockingIOError as error:
        _expect('fixture L181: error.errno == 0 and error.characters_written == 0 [error.errno == 0]', error.errno, 0, '==')
        _expect('fixture L181: error.errno == 0 and error.characters_written == 0 [error.characters_written == 0]', error.characters_written, 0, '==')
    else:
        raise AssertionError('nonblocking buffered flush succeeded; statement=operation(); actual=' + _describe(_unexpected_result))
_expect('fixture L183: writer.closed and raw.closed [writer.closed]', writer.closed, True, 'truth')
_expect('fixture L183: writer.closed and raw.closed [raw.closed]', raw.closed, True, 'truth')
read_fd, write_fd = posix.pipe()
try:
    posix.set_blocking(read_fd, False)
    raw = _io.FileIO(read_fd, closefd=False)
    _expect('fixture L188: raw.read(1) is None', raw.read(1), None, 'is')
    _expect('fixture L189: raw.readinto(bytearray(1)) is None', raw.readinto(bytearray(1)), None, 'is')
    raw.close()
finally:
    posix.close(read_fd)
    posix.close(write_fd)
path = root + '/data'
with _io.FileIO(path, 'w+') as raw:
    _expect("fixture L196: raw.mode == 'wb+'", raw.mode, 'wb+', '==')
    _expect('fixture L197: not posix.get_inheritable(raw.fileno())', posix.get_inheritable(raw.fileno()), False, 'truth')
    _expect("fixture L198: raw.write(b'abc\\ndef') == 7", raw.write(b'abc\ndef'), 7, '==')
    _expect('fixture L199: raw.seek(0) == 0', raw.seek(0), 0, '==')
    _expect("fixture L200: raw.readline() == b'abc\\n'", raw.readline(), b'abc\n', '==')
    _expect('fixture L201: raw.tell() == 4', raw.tell(), 4, '==')
    output = bytearray(3)
    _expect("fixture L203: raw.readinto(output) == 3 and output == b'def' [raw.readinto(output) == 3]", raw.readinto(output), 3, '==')
    _expect("fixture L203: raw.readinto(output) == 3 and output == b'def' [output == b'def']", output, b'def', '==')
    _expect('fixture L204: raw.truncate(3) == 3', raw.truncate(3), 3, '==')
    _expect('fixture L205: raw.name == path and raw.closefd [raw.name == path]', raw.name, path, '==')
    _expect('fixture L205: raw.name == path and raw.closefd [raw.closefd]', raw.closefd, True, 'truth')
raw.close()
fd = posix.open(path, posix.O_RDONLY)
raw = _io.FileIO(fd, closefd=False)
raw.close()
_expect('fixture L210: posix.fstat(fd).st_size == 3', posix.fstat(fd).st_size, 3, '==')
posix.close(fd)
calls = []

def opener(name, flags):
    calls.append(name)
    return posix.open(name, flags, 384)
with _io.open(path, 'w', encoding='utf-8', newline='\r\n', opener=opener) as text:
    _expect('fixture L217: isinstance(text, _io.TextIOWrapper)', isinstance(text, _io.TextIOWrapper), True, 'truth')
    _expect('fixture L218: isinstance(text.buffer, _io.BufferedWriter)', isinstance(text.buffer, _io.BufferedWriter), True, 'truth')
    _expect('fixture L219: isinstance(text.buffer.raw, _io.FileIO)', isinstance(text.buffer.raw, _io.FileIO), True, 'truth')
    _expect("fixture L220: text.mode == 'w'", text.mode, 'w', '==')
    _expect("fixture L221: text.write('α\\nβ') == 3", text.write('α\nβ'), 3, '==')
_expect('fixture L222: calls == [path]', calls, [path], '==')
with _io.open(path, 'rb') as binary:
    _expect("fixture L224: binary.read() == 'α\\r\\nβ'.encode('utf-8')", binary.read(), 'α\r\nβ'.encode('utf-8'), '==')
with _io.open(path, 'r', encoding='utf-8', newline=None) as text:
    _expect("fixture L226: text.read() == 'α\\nβ'", text.read(), 'α\nβ', '==')
with _io.open_code(path) as binary:
    _expect('fixture L228: isinstance(binary, _io.BufferedReader)', isinstance(binary, _io.BufferedReader), True, 'truth')
    _expect("fixture L229: binary.read() == 'α\\r\\nβ'.encode('utf-8')", binary.read(), 'α\r\nβ'.encode('utf-8'), '==')
try:
    _unexpected_result = _io.open(path, 'rb', encoding='utf-8')
except ValueError as error:
    _expect('fixture L231: str(error) == "binary mode doesn\'t take an encoding argument"', str(error), "binary mode doesn't take an encoding argument", '==')
else:
    raise AssertionError("binary encoding accepted; statement=_io.open(path, 'rb', encoding='utf-8'); actual=" + _describe(_unexpected_result))
try:
    _unexpected_result = _io.open(path, 'w', buffering=0)
except ValueError as error:
    _expect('fixture L234: str(error) == "can\'t have unbuffered text I/O"', str(error), "can't have unbuffered text I/O", '==')
else:
    raise AssertionError("unbuffered text accepted; statement=_io.open(path, 'w', buffering=0); actual=" + _describe(_unexpected_result))
raw = _io.BytesIO('é\r\nZ\rQ\n'.encode())
text = _io.TextIOWrapper(raw, encoding='utf-8', newline=None)
text._CHUNK_SIZE = 2
_expect("fixture L239: text.read(2) == 'é\\n'", text.read(2), 'é\n', '==')
cookie = text.tell()
_expect('fixture L241: isinstance(cookie, int)', isinstance(cookie, int), True, 'truth')
_expect("fixture L242: text.read(3) == 'Z\\nQ'", text.read(3), 'Z\nQ', '==')
_expect('fixture L243: text.seek(cookie) == cookie', text.seek(cookie), cookie, '==')
_expect("fixture L244: text.read(3) == 'Z\\nQ'", text.read(3), 'Z\nQ', '==')
_expect('fixture L245: text.seek(0, 2) == 8', text.seek(0, 2), 8, '==')
text.close()
for newline, expected in [(None, ['é\n', 'b\n', 'c\n', 'D']), ('', ['é\r\n', 'b\r', 'c\n', 'D']), ('\n', ['é\r\n', 'b\rc\n', 'D']), ('\r', ['é\r', '\nb\r', 'c\nD']), ('\r\n', ['é\r\n', 'b\rc\nD'])]:
    text = _io.TextIOWrapper(_io.BytesIO('é\r\nb\rc\nD'.encode()), encoding='utf-8', newline=newline)
    text._CHUNK_SIZE = 2
    for line in expected:
        _expect('fixture L258: text.readline() == line', text.readline(), line, '==')
    _expect("fixture L259: text.readline() == ''", text.readline(), '', '==')
    text.close()
text = _io.TextIOWrapper(_io.BytesIO('é\r\nZ\rQ\n'.encode()), encoding='utf-8', newline='')
text._CHUNK_SIZE = 2
_expect("fixture L264: text.readline(2) == 'é\\r'", text.readline(2), 'é\r', '==')
cookie = text.tell()
_expect("fixture L266: text.readline() == '\\n'", text.readline(), '\n', '==')
_expect('fixture L267: text.seek(cookie) == cookie', text.seek(cookie), cookie, '==')
_expect("fixture L268: text.readline() == '\\n'", text.readline(), '\n', '==')
_expect("fixture L269: text.readline() == 'Z\\r'", text.readline(), 'Z\r', '==')
_expect("fixture L270: text.readline() == 'Q\\n'", text.readline(), 'Q\n', '==')
text.close()
raw = _io.BytesIO()
text = _io.TextIOWrapper(raw, encoding='ascii', errors='backslashreplace', write_through=True)
_expect("fixture L274: text.write('β') == 1", text.write('β'), 1, '==')
_expect("fixture L275: raw.getvalue() == b'\\\\u03b2'", raw.getvalue(), b'\\u03b2', '==')
text.reconfigure(encoding='latin-1', errors='strict', newline='\r\n', line_buffering=True)
_expect("fixture L277: text.write('é\\n') == 2", text.write('é\n'), 2, '==')
_expect("fixture L278: raw.getvalue().endswith(b'\\xe9\\r\\n')", raw.getvalue().endswith(b'\xe9\r\n'), True, 'truth')
text.close()
decoder = _io.IncrementalNewlineDecoder(None, True)
_expect("fixture L281: decoder.decode('a\\r', False) == 'a'", decoder.decode('a\r', False), 'a', '==')
_expect("fixture L282: decoder.getstate() == (b'', 1)", decoder.getstate(), (b'', 1), '==')
_expect("fixture L283: decoder.decode('\\nb\\rc\\n', True) == '\\nb\\nc\\n'", decoder.decode('\nb\rc\n', True), '\nb\nc\n', '==')
_expect("fixture L284: decoder.newlines == ('\\r', '\\n', '\\r\\n')", decoder.newlines, ('\r', '\n', '\r\n'), '==')
decoder.reset()
_expect('fixture L286: decoder.newlines is None', decoder.newlines, None, 'is')
audit_events = []
denied_path = root + '/audit-denied'
def audit_hook(event, args):
    if event == 'open':
        audit_events.append((event, args))
        if args[0] == denied_path:
            raise PermissionError('denied by open audit hook')
sys.addaudithook(audit_hook)
write_flags = posix.O_WRONLY | posix.O_CREAT | posix.O_TRUNC | posix.O_CLOEXEC
with _io.FileIO(path, 'wb'):
    pass
_expect('FileIO open audit tuple', audit_events, [('open', (path, 'wb', write_flags))], '==')
audit_events.clear()
with _io.open(path, 'w', encoding='utf-8'):
    pass
_expect('open factory emits one FileIO event', audit_events, [('open', (path, 'w', write_flags))], '==')
audit_events.clear()
def audit_opener(name, flags):
    return posix.open(name, flags)
with _io.FileIO(path, 'r', opener=audit_opener):
    pass
read_flags = posix.O_RDONLY | posix.O_CLOEXEC
_expect('custom opener nesting', audit_events, [('open', (path, 'r', read_flags)), ('open', (path, None, read_flags))], '==')
try:
    returned = _io.FileIO(denied_path, 'w')
except PermissionError as error:
    _expect('open audit denial propagates', str(error), 'denied by open audit hook', '==')
else:
    raise AssertionError('open audit denial: actual=' + _describe(returned) + '; expected PermissionError')
_expect('denied open has no filesystem effect', posix.access(denied_path, posix.F_OK), False, 'is')
modes_path = root + '/modes'
modes = []
for mode in ('w+b', 'r+b', 'a+b', 'wb', 'rb', 'ab'):
    with _io.FileIO(modes_path, mode) as raw:
        modes.append(raw.mode)
_expect('3.15 FileIO modes', modes, ['wb+', 'rb+', 'ab+', 'wb', 'rb', 'ab'], '==')
with _io.open(modes_path, 'w+') as text:
    _expect('3.15 text w+ raw mode', (text.mode, text.buffer.mode, text.buffer.raw.mode), ('w+', 'wb+', 'wb+'), '==')
def _message(function):
    try:
        function()
    except Exception as error:
        return type(error).__name__ + ': ' + str(error)
    return 'no error'
with _io.FileIO(modes_path, 'w') as raw:
    _expect('3.15 readall on write-only', _message(raw.readall), 'UnsupportedOperation: File not open for reading', '==')
    _expect('3.15 readall arguments', _message(lambda: raw.readall(1)), 'TypeError: readall() takes no arguments', '==')
memory = _io.StringIO('hello')
_expect('3.15 StringIO.truncate negative', _message(lambda: memory.truncate(-1)), 'ValueError: negative pos value -1', '==')
_expect('3.15 StringIO.truncate float', _message(lambda: memory.truncate(1.5)), "TypeError: 'float' object cannot be interpreted as an integer", '==')
_expect('3.15 StringIO.truncate huge', _message(lambda: memory.truncate(2**70)), 'OverflowError: Python int too large to convert to C long', '==')
_expect('3.15 StringIO.truncate True', memory.truncate(True), 1, '==')
memory.close()
_expect('3.15 StringIO.truncate closed', _message(lambda: memory.truncate(-1)), 'ValueError: I/O operation on closed file', '==')
wrapper = _io.TextIOWrapper(_io.BytesIO(b'abc'))
wrapper.detach()
_expect('3.15 detached buffer', _message(lambda: wrapper.buffer), 'ValueError: underlying buffer has been detached', '==')
_expect('3.15 buffer is a getset', type(_io.TextIOWrapper.__dict__['buffer']).__name__, 'getset_descriptor', '==')
_expect('3.15 default text encoding in UTF-8 mode', _io.TextIOWrapper(_io.BytesIO()).encoding, 'utf-8', '==')
_expect('3.15 _CHUNK_SIZE deletion', _message(lambda: delattr(_io.TextIOWrapper(_io.BytesIO()), '_CHUNK_SIZE')), "AttributeError: attribute '_CHUNK_SIZE' of '_io.TextIOWrapper' objects cannot be deleted", '==')
class Overread(_io._RawIOBase):
    def readinto(self, buffer):
        return 10
_expect('readinto bounds', _message(lambda: Overread().read(3)), 'ValueError: readinto returned 10 outside buffer size 3', '==')
"#,
        &directory,
    );
}

#[test]
fn buffered_and_text_classes_inherit_object_new() {
    let directory = Directory::new();
    let mut interp = interpreter(Collection::Normal);
    let vm = interp.main_context_mut();
    // CPython 3.15: these classes have no `__new__` of their own; `object.__new__` (also
    // reached as `_io._IOBase.__new__`) allocates an uninitialized instance.
    run(
        vm,
        r"
import _io
for class_ in [_io.BufferedReader, _io.BufferedWriter, _io.BufferedRandom,
               _io.BufferedRWPair, _io.TextIOWrapper, _io._IOBase]:
    assert '__new__' not in class_.__dict__, class_
    assert class_.__new__ is object.__new__, class_
    returned = _io._IOBase.__new__(class_)
    assert type(returned) is class_, returned
for class_ in [_io.BufferedReader, _io.TextIOWrapper]:
    try:
        object.__new__(class_).readable()
    except ValueError as error:
        assert str(error) == 'I/O operation on uninitialized object', str(error)
    else:
        raise AssertionError(class_)
",
        &directory,
    );
}

#[test]
fn native_streams_keep_buffers_codecs_and_paths_rooted() {
    let directory = Directory::new();
    let mut interp = interpreter(Collection::Stress);
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import _io
binary = _io.BytesIO(b'alpha')
view = binary.getbuffer()
view[0] = 65
assert binary.getvalue() == b'Alpha'
view.release()
writer = _io.BufferedWriter(binary, 4)
writer.seek(0, 2)
assert writer.write(b'\n') == 1
writer.flush()
assert writer.detach() is binary
binary.seek(0)
text = _io.TextIOWrapper(binary, encoding='utf-8', newline=None)
assert text.readline() == 'Alpha\n'
cookie = text.tell()
text.seek(0)
assert text.read(1) == 'A'
text.seek(cookie)
assert text.read() == ''
decoder = _io.IncrementalNewlineDecoder(None, True)
assert decoder.decode('\r', False) == ''
assert decoder.decode('\n', True) == '\n'
assert decoder.getstate() == (b'', 0)
text.close()
assert binary.closed
class Path:
    def __fspath__(self):
        return root + '/rooted'
with _io.FileIO(Path(), 'w+') as raw:
    assert raw.write(b'file') == 4
    raw.seek(0)
    assert raw.readall() == b'file'
",
        &directory,
    );
}

#[test]
fn a_native_caller_keeps_its_bytesio_view_during_write() {
    #[inline(never)]
    fn write_with_view(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
        let (stream, source) = (args[0], args[1]);
        let getbuffer_name = intern::intern_static(rt, "getbuffer")?;
        let write_name = intern::intern_static(rt, "write")?;
        let getbuffer = attribute::getattr(rt, stream, getbuffer_name)?;
        let local = [objects::call::call(rt, getbuffer, &[], Value::NONE)?];
        let held = std::hint::black_box(&local);
        let write = attribute::getattr(rt, stream, write_name)?;
        // Both descriptors enter directly from Rust, without starting a nested driver.
        // The view lives only in this native stack slot until the native returns it.
        let result = objects::call::call(rt, write, &[source], Value::NONE);
        let view = std::hint::black_box(held)[0];
        let Err(error) = result else {
            panic!("BytesIO.write accepted a live, native-only view");
        };
        if rt.catch(Exc::BufferError) {
            Ok(view)
        } else {
            Err(error)
        }
    }

    static WRITE_WITH_VIEW: MethodDef = MethodDef::method(
        "_test_write_with_view",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: write_with_view,
        },
    );

    let directory = Directory::new();
    let mut interpreter = interpreter(Collection::Normal);
    let vm = interpreter.main_context_mut();
    let builtins = Gc::<dict::Dict>::exact(vm.builtins()).expect("builtins");
    let key = intern::intern_static(&mut vm.rt, WRITE_WITH_VIEW.name).expect("name");
    let helper =
        descr::new_native_function(&mut vm.rt, &WRITE_WITH_VIEW, Value::NONE).expect("native");
    dict::setitem(&mut vm.rt, builtins, key, helper).expect("install native");
    run(
        vm,
        r"
import _io
stream = _io.BytesIO(b'abc')
view = _test_write_with_view(stream, b'!')
assert view.tobytes() == b'abc'
view.release()
assert stream.write(b'x') == 1
",
        &directory,
    );
}

#[test]
fn text_writes_preserve_callbacks_translation_and_errors() {
    let directory = Directory::new();
    let mut interp = interpreter(Collection::Normal);
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import _io

class Sink:
    def write(self, text):
        events.append(('first', text))
        self.write = lambda s: events.append(('later', s))

events = []
print('one', 'two', file=Sink())
assert events == [('first', 'one'), ('later', ' '), ('later', 'two'), ('later', '\n')]

class SwitchingRaw(_io.BytesIO):
    def write(self, data):
        changing.write = lambda s: events.append(('shadowed', s))
        return super().write(data)

switching = SwitchingRaw()
changing = _io.TextIOWrapper(switching, encoding='utf-8', write_through=True)
print('first', file=changing)
assert switching.getvalue() == b'first' and events[-1] == ('shadowed', '\n')
changing.close()

class Raw(_io.BytesIO):
    @property
    def closed(self):
        return blocked

blocked = False
raw = Raw()
text = _io.TextIOWrapper(_io.BufferedWriter(raw), encoding='utf-8', newline='\r\n',
                         line_buffering=True)
assert text.write('é🙂\n') == 3
assert raw.getvalue() == 'é🙂\r\n'.encode()
assert text.write('keep') == 4
try:
    text.write('discard\ud800')
except UnicodeEncodeError:
    pass
else:
    raise AssertionError('surrogate accepted')
text.flush()
assert raw.getvalue() == 'é🙂\r\nkeep'.encode()
text.reconfigure(errors='surrogatepass', newline='\r')
assert text.write('\ud800\n') == 2
assert raw.getvalue().endswith(b'\xed\xa0\x80\r')

blocked = True
try:
    text.write('\ud800')
except ValueError:
    pass
else:
    raise AssertionError('underlying closed override ignored')
blocked = False
text.close()
",
        &directory,
    );
}

#[test]
fn process_exit_flushes_replaced_stdout_on_every_path() {
    let directory = Directory::new();
    for (index, (ending, expected)) in [
        ("", 0u8),
        ("raise SystemExit(3)\n", 3),
        ("raise RuntimeError('after print')\n", 1),
    ]
    .into_iter()
    .enumerate()
    {
        let output = directory.0.join(format!("output-{index}"));
        let script = directory.0.join(format!("script-{index}.py"));
        let source = format!(
            "import sys\nimport io\nsys.stdout = io.open({:?}, 'w', encoding='utf-8')\nprint('kept')\n{ending}",
            output.to_str().expect("UTF-8 output path")
        );
        std::fs::write(&script, source).expect("script");
        let mut interp = interpreter(Collection::Normal);
        let vm = interp.main_context_mut();
        assert_eq!(
            program::run_file(vm, script.to_str().expect("UTF-8 script path")),
            expected
        );
        assert_eq!(std::fs::read(&output).expect("flushed output"), b"kept\n");
    }
}
