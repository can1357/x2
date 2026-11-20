//! CPython 3.15.2 golden bytes and protocol behavior (source tests use T1–T4).

mod support;

use objects::dict;
use vm::{Driver, VmThread, call, function};

fn interpreter(driver: Driver) -> Box<vm::Interpreter> {
    let mut interp = support::start(support::config(driver, false, true));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm::import::register_native(vm, "marshal", builtins::stdlib::marshal::init);
    interp
}

fn run(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<marshal test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let function = function::new(vm, code, globals, vm.builtins()).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn versions_zero_through_two_match_cpython_bytes_exactly() {
    let mut interp = interpreter(Driver::Match);
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import marshal
assert marshal.version == 6
assert sorted(k for k in vars(marshal) if not k.startswith('__')) == ['dump', 'dumps', 'load', 'loads', 'version']
values = [None, False, True, ..., StopIteration, 0, -1, 2147483647,
          2147483648, -2147483649, 2**200+12345, -(2**200+12345),
          0., -0., 1.2, 1e-5, 1e16, 1e17, complex(1.2, -0.),
          'a b', 'é\ud800', b'\x00\xff', (), (1, 'a b'), [1, None],
          {'a b': 3}, {2, 1, 10}, frozenset({2, 1, 10}), bytearray(b'ab')]
expected = [
'4e', '46', '54', '2e', '53', '6900000000', '69ffffffff', '69ffffff7f',
'6c03000000000000000200', '6cfdffffff010000000200',
'6c0e00000039300000000000000000000000000000000000000000000000002000',
'6cf2ffffff39300000000000000000000000000000000000000000000000002000',
'660130', '66022d30', '6603312e32', '6616312e30303030303030303030303030303031652d3035',
'66113130303030303030303030303030303030', '660531652b3137', '7803312e32022d30',
'7503000000612062', '7505000000c3a9eda080', '730200000000ff', '2800000000',
'280200000069010000007503000000612062', '5b0200000069010000004e',
'7b7503000000612062690300000030', '3c0300000069010000006902000000690a000000',
'3e0300000069010000006902000000690a000000', '73020000006162']
for version in [0, 1, 2]:
    if version == 2:
        expected[12:19] = ['670000000000000000', '670000000000000080',
            '67333333333333f33f', '67f168e388b5f8e43e', '670080e03779c34143',
            '6700a0d88557347643', '79333333333333f33f0000000000000080']
    for value, golden in zip(values, expected):
        data = marshal.dumps(value, version)
        assert data.hex() == golden, (version, value, data.hex(), golden)
        result = marshal.loads(bytes.fromhex(golden))
        assert result == value
        assert marshal.loads(data) == value
        assert marshal.loads(data + b'ignored trailing data') == value
assert marshal.dumps(12, -1) == marshal.dumps(12, 0)
# 3.15: version 6 adds frozendict ('}'), referenceable once complete like slices.
fd = frozendict({'a': 1})
assert marshal.dumps(fd).hex() == marshal.dumps(fd, 6).hex() == 'fdda0161e90100000030', marshal.dumps(fd).hex()
for version in range(6):
    try:
        marshal.dumps(fd, version)
    except ValueError as error:
        assert str(error) == 'unmarshallable object'
    else:
        raise AssertionError(version)
    try:
        marshal.dumps([1, (fd,)], version)
    except ValueError as error:
        assert str(error) == 'unmarshallable object'
    else:
        raise AssertionError(version)
nested = frozendict({'k': [1, 2], 'f': frozendict({'x': None})})
result = marshal.loads(marshal.dumps(nested))
assert result == nested and type(result) is frozendict and type(result['f']) is frozendict
shared = [fd, fd]
data = marshal.dumps(shared)
copy = marshal.loads(data)
assert copy == shared and copy[0] is copy[1] and type(copy[0]) is frozendict
assert marshal.loads(bytes.fromhex('7d30')) == frozendict() and type(marshal.loads(bytes.fromhex('7d30'))) is frozendict
assert marshal.loads(bytes.fromhex('fd7a01616901000000 30'.replace(' ', ''))) == fd
class Sub(frozendict):
    pass
try:
    marshal.dumps(Sub(a=1))
except ValueError as error:
    assert str(error) == 'unmarshallable object'
else:
    raise AssertionError('frozendict subclasses are unmarshallable')
assert marshal.dumps(slice(1, 4, 2), 6) == marshal.dumps(slice(1, 4, 2), 5)
",
    );
}

#[test]
fn legacy_float_formatting_keeps_all_seventeen_significant_digits() {
    let mut interp = interpreter(Driver::Match);
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import marshal
cases = [
(5e-324, '6617342e39343036353634353834313234363534652d333234'),
(2.2250738585072014e-308, '6617322e32323530373338353835303732303134652d333038'),
(1.7976931348623157e308, '6617312e37393736393331333438363233313537652b333038'),
(-1.7976931348623157e308, '66182d312e37393736393331333438363233313537652b333038'),
(0.1, '6613302e3130303030303030303030303030303031'),
(0.3, '6613302e3239393939393939393939393939393939'),
(9999999999999998., '661039393939393939393939393939393938'),
(1.0000000000000002, '6612312e30303030303030303030303030303032'),
(float('-inf'), '66042d696e66'),
]
for value, golden in cases:
    for version in [0, 1]:
        assert marshal.dumps(value, version).hex() == golden
        assert marshal.loads(bytes.fromhex(golden)) == value
assert marshal.dumps(float('nan'), 0).hex() == '66036e616e'
for version in range(6):
    value = marshal.loads(marshal.dumps(float('nan'), version))
    assert value != value
",
    );
}

#[test]
fn references_recursive_containers_and_cpython_reference_records() {
    for driver in [Driver::Match, Driver::Threaded] {
        let mut interp = interpreter(driver);
        let vm = interp.main_context_mut();
        run(
            vm,
            r"
import marshal
for version in [3, 4, 5]:
    a = []
    a.append(a)
    result = marshal.loads(marshal.dumps(a, version))
    assert result[0] is result
    d = {}
    d['self'] = d
    result = marshal.loads(marshal.dumps(d, version))
    assert result['self'] is result
    a = []
    t = (a,)
    a.append(t)
    result = marshal.loads(marshal.dumps(t, version))
    assert result[0][0] is result
    shared = [1, 2]
    result = marshal.loads(marshal.dumps((shared, shared), version))
    assert result[0] is result[1]
result = marshal.loads(bytes.fromhex('db010000007200000000'))
assert result[0] is result
result = marshal.loads(bytes.fromhex('fbda0473656c66720000000030'))
assert result['self'] is result
result = marshal.loads(bytes.fromhex('a901db010000007200000000'))
assert result[0][0] is result
result = marshal.loads(bytes.fromhex('a902db02000000e901000000e9020000007201000000'))
assert result == ([1, 2], [1, 2])
assert result[0] is result[1]
# FLAG_REF is ignored on constants and on TYPE_REF itself.
assert marshal.loads(bytes.fromhex('d47200000000')) is True
assert marshal.loads(bytes.fromhex('490000000001000000')) == 4294967296
",
        );
    }
}

#[test]
fn ascii_interned_strings_unicode_bytes_and_version_five_slices() {
    let mut interp = interpreter(Driver::Match);
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import marshal
import sys
for version in [3, 4, 5]:
    for value in ['', 'a b', 'a b' * 100, 'é', '\ud800', 'a\x00z', b'\x00\xff', bytearray(b'xy')]:
        assert marshal.loads(marshal.dumps(value, version)) == value
assert marshal.dumps('a b', 4)[0] & 127 == ord('z')
assert marshal.dumps('a b' * 100, 4)[0] & 127 == ord('a')
value = sys.intern('interned_name')
assert marshal.dumps(value, 4)[0] & 127 == ord('Z')
assert marshal.dumps(value, 3)[0] & 127 == ord('t')
value = sys.intern('q' * 300)
assert marshal.dumps(value, 4)[0] & 127 == ord('A')
assert marshal.loads(b'Z\x03a b') is sys.intern('a b')
assert marshal.loads(b't\x03\x00\x00\x00a b') is sys.intern('a b')
assert marshal.loads(b'z\x01\xff') == 'ÿ'
for value in [slice(None), slice(1, 4, 2), slice('a b', [3], None)]:
    result = marshal.loads(marshal.dumps(value, 5))
    assert (result.start, result.stop, result.step) == (value.start, value.stop, value.step)
    for version in [0, 1, 2, 3, 4]:
        try:
            marshal.dumps(value, version)
        except ValueError as error:
            assert str(error) == 'unmarshallable object'
        else:
            raise AssertionError('old format accepted slice')
",
    );
}

#[test]
fn buffer_exports_are_retained_across_argument_conversion_and_released() {
    let mut interp = interpreter(Driver::Match);
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import marshal
data = bytearray(b'N')
class Change:
    def __bool__(self):
        data[0] = ord('T')
        return True
assert marshal.loads(data, allow_code=Change()) is True
data.append(0)
data = bytearray(b'N')
class Grow:
    def __bool__(self):
        data.append(0)
        return True
try:
    marshal.loads(data, allow_code=Grow())
except BufferError as error:
    assert str(error) == 'Existing exports of data: object cannot be re-sized'
else:
    raise AssertionError('buffer export was not retained')
# Conversion errors must also release the private view synchronously.
data.append(0)
data = bytearray(b'?')
try:
    marshal.loads(data)
except ValueError:
    pass
data.append(0)
assert marshal.loads(memoryview(b'N')) is None
assert marshal.dumps(memoryview(b'ab'), 2).hex() == '73020000006162'
assert type(marshal.loads(marshal.dumps(bytearray(b'ab')))) is bytes
",
    );
}

#[test]
fn malformed_data_reports_cpython_exception_classes_and_messages() {
    let mut interp = interpreter(Driver::Match);
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
import marshal
cases = [
('', EOFError, 'EOF read where object expected'),
('69', EOFError, 'marshal data too short'),
('7a', EOFError, 'EOF read where not expected'),
('2901', EOFError, 'EOF read where object expected'),
('30', TypeError, 'NULL object in marshal data for object'),
('290130', TypeError, 'NULL object in marshal data for tuple'),
('5b0100000030', TypeError, 'NULL object in marshal data for list'),
('3c0100000030', TypeError, 'NULL object in marshal data for set'),
('3f', ValueError, 'bad marshal data (unknown type code)'),
('7200000000', ValueError, 'bad marshal data (invalid reference)'),
('72ffffffff', ValueError, 'bad marshal data (invalid reference)'),
('be010000007200000000', ValueError, 'bad marshal data (invalid reference)'),
('ba72000000004e4e', ValueError, 'bad marshal data (invalid reference)'),
('73ffffffff', ValueError, 'bad marshal data (bytes object size out of range)'),
('75ffffffff', ValueError, 'bad marshal data (string size out of range)'),
('28ffffffff', ValueError, 'bad marshal data (tuple size out of range)'),
('5bffffffff', ValueError, 'bad marshal data (list size out of range)'),
('3cffffffff', ValueError, 'bad marshal data (set size out of range)'),
('6c00000080', ValueError, 'bad marshal data (long size out of range)'),
('6c010000000000', ValueError, 'bad marshal data (unnormalized long data)'),
('6c020000000080', ValueError, 'bad marshal data (digit out of range in long)'),
('6603616263', ValueError, "could not convert string to float: 'abc'"),
('6603203120', ValueError, "could not convert string to float: ' 1 '"),
('6603315f30', ValueError, "could not convert string to float: '1_0'"),
]
for encoded, kind, message in cases:
    try:
        marshal.loads(bytes.fromhex(encoded))
    except kind as error:
        assert str(error) == message, (encoded, str(error), message)
    else:
        raise AssertionError(encoded)
assert marshal.loads(bytes.fromhex('66023100')) == 1.
assert marshal.loads(bytes.fromhex('7b4e30')) == {}
"#,
    );
}

#[test]
fn binary_file_protocol_is_lazy_exact_and_returns_write_result() {
    let mut interp = interpreter(Driver::Match);
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import marshal
events = []
class Writer:
    def write(self, data):
        events.append(data)
        return 42
assert marshal.dump([1, 2], Writer()) == 42
assert marshal.loads(events[0]) == [1, 2]
try:
    marshal.dump(object(), Writer())
except ValueError as error:
    assert str(error) == 'unmarshallable object'
assert len(events) == 1
class Reader:
    def __init__(self, data):
        self.data = data
        self.position = 0
        self.events = []
    def read(self, count):
        self.events.append(('read', count))
        assert count == 0
        return b''
    def readinto(self, view):
        assert type(view) is memoryview
        assert view.obj is None
        assert not view.readonly
        self.events.append(('readinto', len(view)))
        count = min(len(view), len(self.data) - self.position)
        for index in range(count):
            view[index] = self.data[self.position + index]
        self.position += count
        return count
reader = Reader(marshal.dumps((1, 'a b'), 2) + marshal.dumps(99, 2))
assert marshal.load(reader) == (1, 'a b')
assert marshal.load(reader) == 99
assert reader.position == len(reader.data)
assert reader.events[0] == ('read', 0)
try:
    marshal.load(reader)
except EOFError as error:
    assert str(error) == 'EOF read where object expected'
reader = Reader(b'i\0')
try:
    marshal.load(reader)
except EOFError as error:
    assert str(error) == 'EOF read where not expected'
class BadReader:
    def read(self, count): return ''
try:
    marshal.load(BadReader())
except TypeError as error:
    assert str(error) == 'file.read() returned not bytes but str'
class TooMuch:
    def read(self, count): return b''
    def readinto(self, view): return len(view) + 1
try:
    marshal.load(TooMuch())
except ValueError as error:
    assert str(error) == 'read() returned too much data: 1 bytes requested, 2 returned'
",
    );
}

#[test]
fn argument_errors_code_objects_and_conversion_order() {
    let mut interp = interpreter(Driver::Match);
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
import marshal
cases = [
(lambda: marshal.dumps(), TypeError, 'dumps() takes at least 1 positional argument (0 given)'),
(lambda: marshal.dumps(value=1), TypeError, 'dumps() takes at least 1 positional argument (0 given)'),
(lambda: marshal.dumps(1, 2, 3), TypeError, 'dumps() takes at most 2 positional arguments (3 given)'),
(lambda: marshal.dumps(1, version=2), TypeError, "dumps() got an unexpected keyword argument 'version'"),
(lambda: marshal.loads(), TypeError, 'loads() takes exactly 1 positional argument (0 given)'),
(lambda: marshal.loads(1), TypeError, "a bytes-like object is required, not 'int'"),
(lambda: marshal.dump(1), TypeError, 'dump() takes at least 2 positional arguments (1 given)'),
(lambda: marshal.dumps(1, 2**99), OverflowError, 'Python int too large to convert to C int'),
(lambda: marshal.dumps(1, 1.2), TypeError, "'float' object cannot be interpreted as an integer"),
(lambda: marshal.loads(b'N', allow_code=True, bad=1), TypeError, 'loads() takes at most 2 arguments (3 given)'),
(lambda: marshal.dumps(object()), ValueError, 'unmarshallable object'),
(lambda: marshal.dumps((lambda: None).__code__, allow_code=False), ValueError, 'marshalling code objects is disallowed'),
(lambda: marshal.loads(marshal.dumps((lambda: None).__code__), allow_code=False), ValueError, 'unmarshalling code objects is disallowed'),
(lambda: marshal.loads(b'C\x00\x04\x00\x00\x00X2CO'), ValueError, 'bad marshal data (invalid x2 code object)'),
(lambda: marshal.loads(b'C\x07'), ValueError, 'bad marshal data (unknown code object kind)'),
(lambda: marshal.dumps({(lambda: None).__code__}, allow_code=False), ValueError, 'unmarshallable object'),
(lambda: marshal.loads(b'c', allow_code=False), ValueError, 'unmarshalling code objects is disallowed'),
(lambda: marshal.loads(b'c'), ValueError, 'cannot unmarshal CPython code objects: x2 bytecode is incompatible'),
]
for function, kind, message in cases:
    try:
        function()
    except kind as error:
        assert str(error) == message, (str(error), message)
    else:
        raise AssertionError(message)
def scale(factor):
    return lambda value: value * factor
code = marshal.loads(marshal.dumps(scale.__code__))
assert code is not scale.__code__ and code.co_code == scale.__code__.co_code
assert code.co_cellvars == ('factor',) and type(scale)(code, {})(3)(4) == 12
namespace = {}
exec(marshal.loads(marshal.dumps(compile('def f(x):\n    return [x + i for i in (1, 2)]\nresult = f(1)', 'm', 'exec'))), namespace)
assert namespace['result'] == [2, 3] and namespace['f'].__code__.co_filename == 'm'
pair = marshal.loads(marshal.dumps((code, code)))
assert pair[0] is pair[1]
events = []
class Flag:
    def __bool__(self):
        events.append('bool')
        return True
try:
    marshal.loads(1, allow_code=Flag())
except TypeError:
    pass
assert events == []
assert marshal.loads(b'N', allow_code=Flag()) is None
assert events == ['bool']
class IntChild(int): pass
try:
    marshal.dumps(IntChild(1))
except ValueError as error:
    assert str(error) == 'unmarshallable object'
"#,
    );
}

#[test]
fn marshal_depth_limit_uses_python_depth_not_the_rust_stack() {
    let mut interp = interpreter(Driver::Match);
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import marshal
value = None
for index in range(1999):
    value = (value,)
data = marshal.dumps(value, 2)
result = marshal.loads(data)
for index in range(1999):
    result = result[0]
assert result is None
try:
    marshal.dumps((value,), 2)
except ValueError as error:
    assert str(error) == 'object too deeply nested to marshal'
else:
    raise AssertionError('dump depth limit')
try:
    marshal.loads(b')\x01' * 2000 + b'N')
except ValueError as error:
    assert str(error) == 'recursion limit exceeded'
else:
    raise AssertionError('load depth limit')
cycle = []
cycle.append(cycle)
try:
    marshal.dumps(cycle, 2)
except ValueError as error:
    assert str(error) == 'object too deeply nested to marshal'
",
    );
}
