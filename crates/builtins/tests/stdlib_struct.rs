//! CPython 3.15.2 binary vectors, exact errors and GC-stressed `_struct` integration.

mod support;

use objects::{Gc, dict, intern};
use vm::{Driver, VmThread, call, function};

fn interpreter(driver: Driver) -> Box<vm::Interpreter> {
    let mut interp = support::start(support::config(driver, false, true));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    interp
}

fn run(vm: &mut VmThread, source: &str) {
    let source = format!(
        r"import struct, _struct

def fails(kind, message, function, *args, **kwargs):
    try:
        function(*args, **kwargs)
    except kind as error:
        assert str(error) == message, (type(error), str(error), message)
    else:
        raise AssertionError((function, args, kwargs))

{source}"
    );
    let unit = support::compile(vm, &source, "<struct test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<dict::Dict>::exact(globals).expect("dict");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("key");
    let name = intern::intern_static(&mut vm.rt, "__main__").expect("name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("module name");
    let function = function::new(vm, code, globals, vm.builtins()).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn scalar_formats_byte_orders_alignment_and_ieee_values() {
    for driver in [Driver::Match, Driver::Threaded] {
        let mut interp = interpreter(driver);
        let vm = interp.main_context_mut();
        run(
            vm,
            r"
assert struct.Struct is _struct.Struct
assert struct.error is _struct.error
assert struct.error.__module__ == 'struct'
assert issubclass(struct.error, Exception)
assert struct.error.__doc__ is None
struct.error.example = 7
assert struct.error.example == 7
del struct.error.example
assert sorted(n for n in vars(_struct) if not n.startswith('__')) == ['Struct', '_clearcache', 'calcsize', 'error', 'iter_unpack', 'pack', 'pack_into', 'unpack', 'unpack_from']
values = (-128, 255, -32768, 65535, -2147483648, 4294967295, -123, 4294967295, -9223372036854775808, 18446744073709551615)
for prefix, expected in [
    ('>', '80ff8000ffff80000000ffffffffffffff85ffffffff8000000000000000ffffffffffffffff'),
    ('<', '80ff0080ffff00000080ffffffff85ffffffffffffff0000000000000080ffffffffffffffff'),
]:
    fmt = prefix + 'bBhHiIlLqQ'
    packed = struct.pack(fmt, *values)
    assert packed.hex() == expected
    assert struct.unpack(fmt, packed) == values
    assert struct.calcsize(fmt) == 38
assert struct.pack('!I', 0x12345678) == b'\x12\x34\x56\x78'
assert struct.pack('=I', 0x12345678) == struct.pack('@I', 0x12345678)
assert struct.calcsize('=lL') == 8
for prefix in ['@', '=', '<', '>', '!']:
    for code, width, signed in [('b', 1, True), ('B', 1, False), ('h', 2, True), ('H', 2, False), ('i', 4, True), ('I', 4, False), ('q', 8, True), ('Q', 8, False)]:
        low = -(1 << (width * 8 - 1)) if signed else 0
        high = (1 << (width * 8 - int(signed))) - 1
        for value in [low, high, 0, 1]:
            assert struct.unpack(prefix + code, struct.pack(prefix + code, value)) == (value,)
for fmt, size in [('@bhi', 8), ('@bl', 16), ('@bq', 16), ('@bd', 16), ('@bF', 12), ('@bD', 24), ('@be', 4), ('@b0l', 8), ('@b0q', 8), ('@b0D', 8), ('=bhi', 7), ('<bhi', 7), ('@nNP', 24)]:
    assert struct.calcsize(fmt) == size, (fmt, struct.calcsize(fmt))
assert struct.pack('@bhi', 1, 2, 3) == b'\x01\x00\x02\x00\x03\x00\x00\x00'
assert struct.pack('@b0l', 1) == b'\x01' + b'\x00' * 7
native = (-2**63, 2**64 - 1, -1)
packed = struct.pack('@nNP', *native)
assert struct.unpack('@nNP', packed) == (-2**63, 2**64 - 1, 2**64 - 1)
for fmt, expected in [('>efd', '3e00c01000004009000000000000'), ('<efd', '003e000010c00000000000000940')]:
    packed = struct.pack(fmt, 1.5, -2.25, 3.125)
    assert packed.hex() == expected
    assert struct.unpack(fmt, packed) == (1.5, -2.25, 3.125)
for fmt, expected in [('>FD', '3fc00000c010000040090000000000008000000000000000'), ('<FD', '0000c03f000010c000000000000009400000000000000080')]:
    packed = struct.pack(fmt, complex(1.5, -2.25), complex(3.125, -0.0))
    assert packed.hex() == expected
    result = struct.unpack(fmt, packed)
    assert result == (complex(1.5, -2.25), complex(3.125, -0.0))
    assert struct.pack('>d', result[1].imag).hex() == '8000000000000000'
for value, expected in [(0., '0000'), (-0., '8000'), (2**-24, '0001'), (2**-25, '0000'), (3 * 2**-25, '0002'), (1.00048828125, '3c00'), (1.00146484375, '3c02'), (65504., '7bff'), (65519., '7bff')]:
    assert struct.pack('>e', value).hex() == expected
for code in ['e', 'f', 'd']:
    for prefix in ['@', '=', '<', '>', '!']:
        for value in [0., -0., float('inf'), float('-inf')]:
            output = struct.unpack(prefix + code, struct.pack(prefix + code, value))[0]
            assert output == value
            assert struct.pack('>d', output) == struct.pack('>d', value)
        output = struct.unpack(prefix + code, struct.pack(prefix + code, float('nan')))[0]
        assert output != output
assert struct.unpack('?', b'\xff') == (True,)
assert struct.pack('3?', [], [1], None) == b'\x00\x01\x00'
assert struct.unpack('2c', b'ab') == (b'a', b'b')
negative_nan = struct.unpack('>d', bytes.fromhex('fff8000000000000'))[0]
assert negative_nan != negative_nan
assert struct.pack('>d', negative_nan).hex() == 'fff8000000000000'
",
        );
    }
}

#[test]
fn format_grammar_strings_pascal_and_compiled_objects() {
    for driver in [Driver::Match, Driver::Threaded] {
        let mut interp = interpreter(driver);
        let vm = interp.main_context_mut();
        run(
            vm,
            r#"
assert struct.calcsize('') == 0
assert struct.pack('') == b'' and struct.unpack('', b'') == ()
assert struct.calcsize(' i\t h\n2B') == 8
assert struct.pack('>3s6p2x0s0p', b'abcdef', b'abcdefghi', b'ignored', b'ignored').hex() == '6162630561626364650000'
assert struct.unpack('>3s6p2x0s0p', bytes.fromhex('6162630561626364650000')) == (b'abc', b'abcde', b'', b'')
assert struct.pack('4s', b'a') == b'a\0\0\0'
assert struct.pack('0s0p', b'a', b'b') == b''
assert struct.unpack('0s0p', b'') == (b'', b'')
assert struct.pack('1p', b'abc') == b'\0'
assert struct.unpack('5p', b'\xffabcd') == (b'abcd',)
assert struct.pack('300p', b'a' * 400) == b'\xff' + b'a' * 299
assert struct.unpack('300p', b'\xff' + b'a' * 299) == (b'a' * 255,)
assert struct.pack('3s3p', bytearray(b'abcd'), bytearray(b'efgh')) == b'abc\x02ef'
class B(bytes): pass
class A(bytearray): pass
assert struct.pack('c2s3p', B(b'a'), A(b'bc'), B(b'def')) == b'abc\x02de'
s = struct.Struct(format=b'>h2s')
assert s.format == '>h2s' and s.size == 4
import _weakref
assert _weakref.ref(s)() is s
assert repr(s) == "Struct('>h2s')"
assert s.pack(7, b'abc') == b'\0\x07ab'
assert s.unpack(b'\0\x07ab') == (7, b'ab')
assert s.__sizeof__() == 160
fails(AttributeError, 'readonly attribute', setattr, s, 'format', 'i')
fails(AttributeError, 'readonly attribute', setattr, s, 'size', 10)
fails(AttributeError, 'readonly attribute', delattr, s, 'format')
assert type(struct.Struct.__dict__['format']).__name__ == 'member_descriptor' == type(struct.Struct.__dict__['size']).__name__
import warnings
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter('always')
    s.__init__('>h2s')
    s.__init__('<I')
    assert s.format == '<I' and s.size == 4 and s.pack(7) == b'\x07\0\0\0'
    fails(struct.error, 'bad char in struct format', s.__init__, 'z')
    assert s.format == '<I'
assert [(w.category, str(w.message)) for w in caught] == [(FutureWarning, 'Re-initialization of Struct by calling the __init__() method will not work in future Python versions')] * 2
class Child(struct.Struct): pass
child = Child('>h')
assert repr(child) == "Child('>h')" and child.pack(4) == b'\0\x04'
class Outer:
    class Inner(struct.Struct): pass
assert repr(Outer.Inner('i')) == "Inner('i')"
class Slotted(struct.Struct):
    __slots__ = ('first', 'second')
assert Slotted('i').__sizeof__() == 144
raw = struct.Struct.__new__(struct.Struct)
assert raw.size == -1
fails(AttributeError, "'_struct.Struct' object has no attribute 'format'", getattr, raw, 'format')
fails(RuntimeError, 'Struct object is not initialized', raw.pack)
raw.__init__('2B')
assert raw.pack(1, 2) == b'\x01\x02'
for fmt, message in [('z', 'bad char in struct format'), ('2 i', 'bad char in struct format'), ('> n', 'bad char in struct format'), ('=P', 'bad char in struct format'), ('<N', 'bad char in struct format'), (' @i', 'bad char in struct format'), ('i@', 'bad char in struct format'), ('12', 'repeat count given without format specifier'), ('i\0', 'embedded null character'), ('9223372036854775808x', 'total struct size too long'), ('9223372036854775807h', 'total struct size too long')]:
    fails(struct.error, message, struct.calcsize, fmt)
fails(TypeError, 'Struct() argument 1 must be a str or bytes object, not int', struct.Struct, 1)
fails(TypeError, 'Struct() argument 1 must be a str or bytes object, not bytearray', struct.Struct, bytearray(b'i'))
fails(TypeError, "cannot use 'bytearray' as a dict key (unhashable type: 'bytearray')", struct.calcsize, bytearray(b'i'))
fails(ValueError, 'non-ASCII character in struct format', struct.calcsize, '\u00e9')
fails(TypeError, "Struct() missing required argument 'format' (pos 1)", struct.Struct)
fails(TypeError, "Struct() missing required argument 'format' (pos 1)", struct.Struct, wrong='i')
fails(TypeError, 'Struct() takes at most 1 argument (2 given)', struct.Struct, 'i', format='h')
assert _struct._clearcache() is None
for count in range(110):
    assert struct.calcsize(str(count) + 'x') == count
assert struct.calcsize('i') == 4
"#,
        );
    }
}

#[test]
fn index_float_complex_truth_conversions_and_exact_range_errors() {
    for driver in [Driver::Match, Driver::Threaded] {
        let mut interp = interpreter(driver);
        let vm = interp.main_context_mut();
        run(
            vm,
            r#"
class Index:
    def __index__(self): return 7
class Real:
    def __float__(self): return 1.5
class Complex:
    def __complex__(self): return 1.5 - 2.25j
class Truth:
    def __bool__(self): return True
for code in ['b', 'B', 'h', 'H', 'i', 'I', 'l', 'L', 'q', 'Q', 'n', 'N', 'P']:
    assert struct.unpack(code, struct.pack(code, Index())) == (7,)
for code in ['e', 'f', 'd']:
    assert struct.unpack(code, struct.pack(code, Real())) == (1.5,)
for code in ['F', 'D']:
    assert struct.unpack(code, struct.pack(code, Complex())) == (1.5 - 2.25j,)
    assert struct.unpack(code, struct.pack(code, Real())) == (1.5 + 0j,)
    assert struct.unpack(code, struct.pack(code, Index())) == (7 + 0j,)
assert struct.pack('?', Truth()) == b'\1'
class IntSubclass(int):
    def __index__(self): raise AssertionError('native int storage required')
assert struct.pack('i', IntSubclass(3)) == struct.pack('i', 3)
class FloatSubclass(float):
    def __float__(self): raise AssertionError('native float storage required')
assert struct.pack('d', FloatSubclass(2.)) == struct.pack('d', 2.)
class Broken:
    def __index__(self): raise RuntimeError('index callback')
    def __float__(self): raise RuntimeError('float callback')
    def __complex__(self): raise RuntimeError('complex callback')
    def __bool__(self): raise RuntimeError('truth callback')
class Wrong:
    def __index__(self): return 2.5
fails(RuntimeError, 'index callback', struct.pack, 'i', Broken())
fails(RuntimeError, 'index callback', struct.pack, 'P', Broken())
fails(RuntimeError, 'truth callback', struct.pack, '?', Broken())
fails(TypeError, 'Wrong.__index__() must return an int, not float', struct.pack, 'i', Wrong())
fails(struct.error, 'required argument is not a float', struct.pack, 'd', Broken())
fails(struct.error, 'required argument is not a complex', struct.pack, 'F', Broken())
for prefix in ['@', '=', '<', '>', '!']:
    for code, width, signed in [('b', 1, True), ('B', 1, False), ('h', 2, True), ('H', 2, False), ('i', 4, True), ('I', 4, False), ('l', 8 if prefix == '@' else 4, True), ('L', 8 if prefix == '@' else 4, False), ('q', 8, True), ('Q', 8, False)]:
        low = -(1 << (8 * width - 1)) if signed else 0
        high = (1 << (8 * width - int(signed))) - 1
        message = "'%s' format requires %s <= number <= %s" % (code, low, high)
        for value in [low - 1, high + 1, -(2**100), 2**100]:
            fails(struct.error, message, struct.pack, prefix + code, value)
for code, low, high in [('n', -2**63, 2**63 - 1), ('N', 0, 2**64 - 1)]:
    for value in [low - 1, high + 1]:
        fails(struct.error, "'%s' format requires %s <= number <= %s" % (code, low, high), struct.pack, code, value)
fails(struct.error, 'int too large to convert', struct.pack, 'P', 2**64)
fails(struct.error, 'int too large to convert', struct.pack, 'P', -2**63 - 1)
for code in ['i', 'P']:
    fails(struct.error, 'required argument is not an integer', struct.pack, code, 1.5)
fails(struct.error, 'required argument is not a float', struct.pack, 'f', '1')
fails(struct.error, 'required argument is not a complex', struct.pack, 'F', '1j')
fails(struct.error, 'char format requires a bytes object of length 1', struct.pack, 'c', b'aa')
fails(struct.error, 'char format requires a bytes object of length 1', struct.pack, 'c', bytearray(b'a'))
fails(struct.error, "argument for 's' must be a bytes object", struct.pack, 's', memoryview(b'a'))
fails(struct.error, "argument for 'p' must be a bytes object", struct.pack, 'p', 'a')
fails(OverflowError, 'float too large to pack with e format', struct.pack, 'e', 65520.)
fails(OverflowError, 'float too large to pack with f format', struct.pack, 'f', 1e100)
# Native complex narrowing intentionally differs from foreign-endian scalar packing.
assert struct.pack('<F', complex(1., 1e100)).hex() == '0000803f0000807f'
fails(OverflowError, 'float too large to pack with f format', struct.pack, '>F', complex(1., 1e100))
"#,
        );
    }
}

#[test]
fn writable_buffers_offsets_partial_writes_and_callback_pins() {
    for driver in [Driver::Match, Driver::Threaded] {
        let mut interp = interpreter(driver);
        let vm = interp.main_context_mut();
        run(
            vm,
            r#"
s = struct.Struct('>I')
b = bytearray(b'abcdefghij')
assert struct.pack_into('>I', b, 2, 0x12345678) is None
assert b == b'ab\x12\x34\x56\x78ghij'
assert s.unpack_from(b, 2) == (0x12345678,)
assert struct.unpack_from('>I', buffer=b, offset=-8) == (0x12345678,)
assert s.unpack_from(buffer=b, offset=2) == (0x12345678,)
s.pack_into(b, -4, 0x01020304)
assert b[-4:] == b'\x01\x02\x03\x04'
# ADR 0009: a hidden parent temporary can remain in a dead VM register.
# Name and release both views; this named-parent form also matches CPython.
parent = memoryview(b)
view = parent[2:6]
s.pack_into(view, 0, 9)
assert s.unpack(view) == (9,)
view.release()
fails(BufferError, 'Existing exports of data: object cannot be re-sized', b.append, 42)
parent.release()
b.append(42)
class Offset:
    def __index__(self): return 1
assert struct.unpack_from('c', b'ab', Offset()) == (b'b',)
for function, args, kind, message in [
    (struct.unpack, ('i', b'123'), struct.error, 'unpack requires a buffer of 4 bytes'),
    (struct.unpack, ('i', 1), TypeError, "a bytes-like object is required, not 'int'"),
    (struct.unpack_from, ('i', b'1234', -1), struct.error, 'not enough data to unpack 4 bytes at offset -1'),
    (struct.unpack_from, ('i', b'1234', -5), struct.error, 'offset -5 out of range for 4-byte buffer'),
    (struct.unpack_from, ('i', b'1234', 2), struct.error, 'unpack_from requires a buffer of at least 6 bytes for unpacking 4 bytes at offset 2 (actual buffer size is 4)'),
    (struct.pack_into, ('i', bytearray(4), -1, 1), struct.error, 'no space to pack 4 bytes at offset -1'),
    (struct.pack_into, ('i', bytearray(4), -5, 1), struct.error, 'offset -5 out of range for 4-byte buffer'),
    (struct.pack_into, ('i', bytearray(4), 2, 1), struct.error, 'pack_into requires a buffer of at least 6 bytes for packing 4 bytes at offset 2 (actual buffer size is 4)'),
    (struct.pack_into, ('i', b'1234', 0, 1), TypeError, 'pack_into() argument 2 must be read-write bytes-like object, not bytes'),
    (struct.pack_into, ('i', memoryview(b'1234'), 0, 1), TypeError, 'pack_into() argument 2 must be read-write bytes-like object, not memoryview'),
    (struct.pack_into, ('i', memoryview(bytearray(8))[::2], 0, 1), TypeError, 'pack_into() argument 2 must be read-write bytes-like object, not memoryview'),
    (struct.unpack, ('4s', memoryview(b'12345678')[::2]), BufferError, 'memoryview: underlying buffer is not C-contiguous'),
    (struct.unpack_from, ('i', b'1234', 1.0), TypeError, "'float' object cannot be interpreted as an integer"),
    (struct.unpack_from, ('i', b'1234', 10**100), OverflowError, 'Python int too large to convert to C ssize_t'),
    (struct.pack_into, ('i', bytearray(4), 10**100, 1), OverflowError, 'Python int too large to convert to C ssize_t'),
]:
    fails(kind, message, function, *args)
fails(struct.error, 'pack expected 1 items for packing (got 0)', struct.pack, 'i')
fails(TypeError, 'pack_into expected at least 3 arguments, got 1', struct.pack_into, 'i')
fails(TypeError, 'pack_into expected at least 3 arguments, got 2', struct.pack_into, 'i', bytearray(4))
fails(TypeError, 'pack expected at least 1 argument, got 0', struct.pack)
fails(TypeError, 'pack_into expected at least 2 arguments, got 1', s.pack_into, bytearray(4))
fails(TypeError, 'pack_into() argument 1 must be read-write bytes-like object, not bytes', s.pack_into, b'1234', 'x')
fails(TypeError, "'str' object cannot be interpreted as an integer", s.pack_into, bytearray(4), 'x')
fails(struct.error, 'pack_into expected 1 items for packing (got 0)', s.pack_into, bytearray(4), 0)
import warnings
# 3.15: `Zf`/`Zd` complex aliases and ASCII-only formats.
assert struct.calcsize('Zf') == 8 and struct.calcsize('2Zd') == 32 and struct.calcsize('bZd') == 24 and struct.calcsize('<bZd') == 17
assert struct.pack('Zf', 1+2j) == struct.pack('F', 1+2j) and struct.unpack('>Zd', struct.pack('>D', 3j)) == (3j,)
assert struct.Struct('2Zd').format == '2Zd'
for fmt in ('Z', 'Zx', 'Z d', '1Z'):
    fails(struct.error, 'bad char in struct format', struct.calcsize, fmt)
for fmt in ('\xe9', b'\xff', '\udcff'):
    fails(ValueError, 'non-ASCII character in struct format', struct.calcsize, fmt)
fails(struct.error, 'required argument is not a complex', struct.pack, 'Zf', 'x')
# 3.15: __new__ compiles; subclass __init__ arguments only warn.
class CustomInit(struct.Struct):
    def __init__(self, *args, **kwargs):
        pass
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter('always')
    assert CustomInit('i').format == 'i'
    assert CustomInit().size == -1
    assert CustomInit('i', 'h').size == -1
    assert CustomInit('\xe9').size == -1
assert [(w.category, str(w.message)) for w in caught] == [
    (DeprecationWarning, "Struct() missing required argument 'format' (pos 1)"),
    (DeprecationWarning, 'Struct() takes at most 1 argument (2 given)'),
    (DeprecationWarning, "Invalid 'format' argument for Struct.__new__(): non-ASCII character in struct format"),
]
class PlainChild(struct.Struct):
    pass
fails(TypeError, "Struct() missing required argument 'format' (pos 1)", PlainChild)
fails(TypeError, 'Struct() takes at most 1 argument (2 given)', PlainChild, 'i', 'h')
explicit = struct.Struct.__new__(struct.Struct, 'i')
explicit.__init__('h')
assert explicit.format == 'i'
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter('always')
    explicit.__init__('h')
assert explicit.format == 'h' and [str(w.message) for w in caught] == ['Re-initialization of Struct by calling the __init__() method will not work in future Python versions']
class NewOverride(struct.Struct):
    def __new__(cls, *args):
        return super().__new__(cls, *args)
assert repr(NewOverride('i')) == "NewOverride('i')"
fails(TypeError, "Struct() missing required argument 'format' (pos 1)", NewOverride)
fails(struct.error, 'pack_into expected 1 items for packing (got 0)', struct.pack_into, 'i', bytearray(4), 0)
fails(TypeError, "unpack_from() missing required argument 'buffer' (pos 2)", struct.unpack_from, 'i')
fails(TypeError, "argument for unpack_from() given by name ('buffer') and position (1)", s.unpack_from, b'1234', buffer=b'1234')
# The whole record is cleared first; earlier fields are observable during callbacks.
b = bytearray(b'xxx')
class Observe:
    def __index__(self):
        assert b == b'\x01\x00\x00'
        return 7
struct.pack_into('3B', b, 0, 1, Observe(), 3)
assert b == b'\x01\x07\x03'
class Boom:
    def __index__(self): raise RuntimeError('stop')
b = bytearray(b'xxx')
fails(RuntimeError, 'stop', struct.pack_into, '3B', b, 0, 1, Boom(), 3)
assert b == b'\x01\0\0'
b.append(4)
b = bytearray(b'xxxxxxxx')
fails(OverflowError, 'float too large to pack with f format', struct.pack_into, '>F', b, 0, complex(1., 1e100))
assert b.hex() == '3f80000000000000'
# Exports stay pinned through __index__, and are released even after exceptions.
b = bytearray(4)
class Resize:
    def __index__(self):
        b.append(1)
        return 5
fails(BufferError, 'Existing exports of data: object cannot be re-sized', struct.pack_into, 'I', b, 0, Resize())
b.append(1)
# Reinitialization inside a conversion callback: the result takes the new size, which may
# not exceed the original allocation.
s = struct.Struct('2B')
class Reinit:
    def __index__(self):
        with warnings.catch_warnings():
            warnings.simplefilter('ignore')
            s.__init__('100x')
        return 7
fails(ValueError, 'size larger than allocated size', s.pack, Reinit(), 8)
assert s.size == 100
s = struct.Struct('4B')
class Shrink:
    def __index__(self):
        with warnings.catch_warnings():
            warnings.simplefilter('ignore')
            s.__init__('2B')
        return 7
assert s.pack(Shrink(), 8, 9, 10) == b'\x07\x08'
warnings.filterwarnings('ignore', category=FutureWarning)
s = struct.Struct('>I')
class OffsetReinit:
    def __index__(self):
        s.__init__('>4B')
        return 0
assert s.unpack_from(b'\1\2\3\4', OffsetReinit()) == (1, 2, 3, 4)
s = struct.Struct('>I')
class PackOffsetReinit:
    def __index__(self):
        s.__init__('>f')
        return 0
b = bytearray(4)
s.pack_into(b, PackOffsetReinit(), 1)
assert b.hex() == '3f800000'
s = struct.Struct('2B')
class ShrinkOffset:
    def __index__(self):
        s.__init__('B')
        return 0
b = bytearray(2)
fails(struct.error, 'pack_into expected 1 items for packing (got 2)', s.pack_into, b, ShrinkOffset(), 7, 8)
assert b == b'\0\0'
class ReadResize:
    def __index__(self):
        b.append(1)
        return 0
fails(BufferError, 'Existing exports of data: object cannot be re-sized', s.unpack_from, b, ReadResize())
b.append(1)
"#,
        );
    }
}

#[test]
fn iter_unpack_live_views_pins_lifetimes_and_stdlib_record_shapes() {
    for driver in [Driver::Match, Driver::Threaded] {
        let mut interp = interpreter(driver);
        let vm = interp.main_context_mut();
        run(
            vm,
            r#"
import gc
from operator import length_hint
s = struct.Struct('>h')
b = bytearray(b'\0\x01\0\x02\0\x03')
i = s.iter_unpack(b)
assert type(i).__module__ == '_struct'
assert type(i).__name__ == 'unpack_iterator'
assert iter(i) is i and length_hint(i) == 3
assert next(i) == (1,) and length_hint(i) == 2
b[3] = 9
gc.collect()
assert next(i) == (9,)
assert next(i) == (3,) and length_hint(i) == 0
fails(BufferError, 'Existing exports of data: object cannot be re-sized', b.append, 1)
fails(StopIteration, '', next, i)
b.append(1)
assert length_hint(i) == 0
fails(StopIteration, '', next, i)
fails(TypeError, "cannot create '_struct.unpack_iterator' instances", type(i))
assert list(struct.iter_unpack('2B', b'\1\2\3\4')) == [(1, 2), (3, 4)]
assert list(struct.iter_unpack('c', b'')) == []
s = struct.Struct('B')
zero = s.iter_unpack(b'12')
s.__init__('0B')
assert next(zero) == () and next(zero) == ()
assert length_hint(zero) == 0
fails(struct.error, 'cannot iteratively unpack with a struct of length 0', struct.iter_unpack, '0s', b'')
fails(struct.error, 'iterative unpacking requires a buffer of a multiple of 4 bytes', struct.iter_unpack, 'I', b'abc')
# Iterators keep both the Struct and buffer alive under collection at every allocation.
i = struct.Struct('>I').iter_unpack(bytearray(struct.pack('>4I', 2**32 - 1, 7, 8, 9)))
gc.collect()
assert list(i) == [(2**32 - 1,), (7,), (8,), (9,)]
# Large records exercise rooted tuple construction and the non-stack snapshot path.
record = struct.pack('300H', *range(300))
assert struct.unpack('300H', record) == tuple(range(300))
assert list(struct.iter_unpack('300H', bytearray(record + record))) == [tuple(range(300)), tuple(range(300))]
# Concrete layouts consumed by pickle, zipfile, plistlib, gzip, tarfile and zoneinfo.
for fmt, size in [('<4s4H2LH', 22), ('<4s4B4HL2L5H2L', 46), ('<4s2B4HL2L2H', 30), ('>6xBBQQQ', 32), ('<BBIxx', 8), ('>lbb', 6), ('148B8x356B', 512), ('<4sLBB', 10)]:
    assert struct.calcsize(fmt) == size, (fmt, struct.calcsize(fmt))
header = struct.pack('<4sLBB', b'\x1f\x8b\x08\0', 123456, 2, 255)
assert struct.unpack('<4sLBB', header) == (b'\x1f\x8b\x08\0', 123456, 2, 255)
assert struct.unpack('!3I', struct.pack('!3I', 1, 2**31, 2**32 - 1)) == (1, 2**31, 2**32 - 1)
"#,
        );
    }
}

#[test]
fn python_buffer_protocol_uses_one_correctly_flagged_export() {
    for driver in [Driver::Match, Driver::Threaded] {
        let mut interp = interpreter(driver);
        let vm = interp.main_context_mut();
        run(
            vm,
            r"
class Exporter:
    def __init__(self, data):
        self.data = bytearray(data)
        self.flags = []
    def __buffer__(self, flags):
        self.flags.append(flags)
        return memoryview(self.data)
    def __release_buffer__(self, view):
        pass
source = Exporter(b'\x01\x02\x03\x04')
assert struct.unpack('4B', source) == (1, 2, 3, 4)
assert source.flags == [0]
source.flags.clear()
assert struct.unpack_from('2B', source, 1) == (2, 3)
assert source.flags == [0]
source.flags.clear()
struct.pack_into('2B', source, 1, 7, 8)
assert source.data == b'\x01\x07\x08\x04' and source.flags == [1]
source.flags.clear()
i = struct.iter_unpack('2B', source)
assert source.flags == [0]
assert next(i) == (1, 7)
source.data[3] = 9
assert next(i) == (8, 9)
assert source.flags == [0]
fails(StopIteration, '', next, i)
",
        );
    }
}
