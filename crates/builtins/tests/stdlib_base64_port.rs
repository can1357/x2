//! The `base64` port against its source.
//!
//! One program records the module's surface (every name in namespace order with its kind or
//! value, each function's name, module, signature and docstring, `__all__`), then behavior:
//! every function on `bytes`, `bytearray`, `memoryview`, ASCII and non-ASCII `str` and
//! invalid inputs, with their results and errors (message and chaining), the warnings
//! `b64decode` and `urlsafe_b64decode` issue (category, text and the reporting line), the
//! globals the source reads at call time patched (`binascii`, `_bytes_from_decode_data`,
//! `MAXLINESIZE`, `bytes_types`, a `binascii` attribute; in a fresh copy of the module and the
//! cached one), a `str` subclass overriding `encode`, pickling by reference, and the file
//! helpers. It runs once with the port and once with `-X native_stdlib=off`; the records must
//! be equal.
//!
//! Budget: two Match interpreters, normal GC; no files.

mod support;
#[path = "support/port_report.rs"]
mod port_report;

const REPORT: &str = r#"
import builtins, sys, io, pickle, inspect, warnings
import base64, binascii

out = []
def note(*parts):
    out.append(' | '.join(str(p) for p in parts))

def chain(error):
    context = error.__context__
    cause = error.__cause__
    return (type(context).__name__ if context is not None else None,
            type(cause).__name__ if cause is not None else None, error.__suppress_context__)

def attempt(label, function):
    try:
        note(label, 'ok', repr(function()))
    except BaseException as error:
        note(label, 'raised', type(error).__name__, str(error), chain(error))

def describe(value):
    kind = type(value).__name__
    if callable(value) and kind in ('builtin_function_or_method', 'function'):
        return 'callable %s %s %s %r %s' % (value.__name__, value.__qualname__, value.__module__,
                                            value.__doc__, inspect.signature(value))
    if isinstance(value, (int, str, bytes, float, type(None), list, tuple)):
        return kind + ' ' + repr(value)
    return kind

note('doc', repr(base64.__doc__))
note('all', base64.__all__)
for name, value in list(vars(base64).items()):
    if name.startswith('__') and name.endswith('__') and name != '__all__':
        continue
    note('name', name, describe(value))

samples = [b'', b'f', b'fo', b'foo', b'foob', bytes(range(256)), bytearray(b'hello'), memoryview(b'world'),
           b'\xfb\xff\xfe', 'ascii text', 'n\xe9e', 12, None, [1, 2]]
encoders = ['b64encode', 'standard_b64encode', 'urlsafe_b64encode', 'b32encode', 'b32hexencode', 'b16encode',
            'a85encode', 'b85encode', 'z85encode', 'encodebytes']
decoders = ['b64decode', 'standard_b64decode', 'urlsafe_b64decode', 'b32decode', 'b32hexdecode', 'b16decode',
            'a85decode', 'b85decode', 'z85decode', 'decodebytes', '_bytes_from_decode_data', '_input_type_check']
for name in encoders:
    for sample in samples:
        attempt('%s %r' % (name, sample if not isinstance(sample, memoryview) else 'memoryview'),
                lambda: getattr(base64, name)(sample))
encoded = {
    'b64decode': [b'Zm9v', 'Zm9vYg==', b'Zm9vYg', b'Zm 9v\n', b'Zm9v!', b'-_-_', b'+/+/', 'Zm9v\xe9', bytearray(b'YQ=='), 12],
    'standard_b64decode': [b'Zm9v', b'YQ'],
    'urlsafe_b64decode': [b'-_-_', b'+/+/', b'YQ', b'YQ==', 'Zm9v', 'x\xe9'],
    'b32decode': [b'MZXW6===', 'mzxw6===', b'MZXW6', b'0O1L', b'!!!!'],
    'b32hexdecode': [b'CPNMU===', 'cpnmu===', b'CPNMU'],
    'b16decode': [b'666F6F', '666f6f', b'66 6F', b'6', b'ZZ'],
    'a85decode': [b'AoDS', b'<~AoDS~>', b'z', b'y', b'AoD S\n'],
    'b85decode': [b'W^Zp', b'W^Z', b'!!!'],
    'z85decode': [b'w]zP', b'w]z'],
    'decodebytes': [b'Zm9v\n', b'YQ==\n', memoryview(b'Zm9v'), 'Zm9v'],
    '_bytes_from_decode_data': [b'x', 'x', bytearray(b'y'), memoryview(b'z'), 'x\xe9', 3, [1]],
    '_input_type_check': [b'x', bytearray(b'x'), memoryview(b'xy'), memoryview(b'abcd').cast('B', (2, 2)),
                          memoryview(b'abcd').cast('h'), 'x', 3],
}
for name, inputs in encoded.items():
    for value in inputs:
        attempt('%s %r' % (name, value if not isinstance(value, memoryview) else 'memoryview'),
                lambda: getattr(base64, name)(value))

# keywords, defaults and argument errors
attempt('b64encode altchars', lambda: base64.b64encode(b'\xfb\xff', altchars=b'-_'))
attempt('b64encode altchars bad', lambda: base64.b64encode(b'x', altchars=b'-'))
attempt('b64encode padded', lambda: base64.b64encode(b'x', padded=False))
attempt('b64encode wrapcol', lambda: base64.b64encode(bytes(40), wrapcol=16))
attempt('b64encode positional kw', lambda: base64.b64encode(b'x', None, False))
attempt('b64encode unknown kw', lambda: base64.b64encode(b'x', foo=1))
attempt('b64encode missing', lambda: base64.b64encode())
attempt('b64encode twice', lambda: base64.b64encode(b'x', s=b'y'))
attempt('b64decode altchars', lambda: base64.b64decode(b'-_-_', altchars=b'-_'))
attempt('b64decode altchars str', lambda: base64.b64decode('-_-_', altchars='-_'))
attempt('b64decode altchars bad', lambda: base64.b64decode(b'YQ', altchars=b'abc'))
attempt('b64decode validate', lambda: base64.b64decode(b'Zm9v!', validate=True))
attempt('b64decode ignorechars', lambda: base64.b64decode(b'Zm 9v', ignorechars=b' '))
attempt('b64decode ignorechars altchars', lambda: base64.b64decode(b'-_ -_', altchars=b'-_', ignorechars=b' '))
attempt('b64decode not specified', lambda: base64.b64decode(b'Zm9v!', validate=base64._NOT_SPECIFIED,
                                                             ignorechars=base64._NOT_SPECIFIED))
attempt('b64decode padded', lambda: base64.b64decode(b'YQ', padded=False))
attempt('b64decode canonical', lambda: base64.b64decode(b'YR==', canonical=True))
attempt('b32decode map01', lambda: base64.b32decode(b'MZXW6Y10', map01=b'L'))
attempt('b32decode map01 str', lambda: base64.b32decode('MZXW6YI0', map01='I'))
attempt('b32decode casefold', lambda: base64.b32decode(b'mzxw6===', casefold=True))
attempt('b32encode wrapcol', lambda: base64.b32encode(bytes(20), wrapcol=8))
attempt('b16encode wrapcol', lambda: base64.b16encode(b'\x01\x02\x03\x04\x05', wrapcol=4))
attempt('b16encode wrapcol 1', lambda: base64.b16encode(b'\x01\x02', wrapcol=1))
attempt('b16encode wrapcol negative', lambda: base64.b16encode(b'\x01', wrapcol=-1))
attempt('b16encode wrapcol float', lambda: base64.b16encode(b'\x01\x02', wrapcol=3.5))
attempt('b16decode casefold', lambda: base64.b16decode(b'6f6F', casefold=True))
attempt('b16decode ignorechars', lambda: base64.b16decode(b'66 6F', ignorechars=b' '))
attempt('b16decode ignorechars view', lambda: base64.b16decode(b'66 6F', ignorechars=bytearray(b' ')))
attempt('b16decode lower ignored', lambda: base64.b16decode(b'66a6F', ignorechars=b'a'))
attempt('a85encode options', lambda: base64.a85encode(b'    abcd', foldspaces=True, adobe=True, wrapcol=6, pad=True))
attempt('a85decode options', lambda: base64.a85decode(b'<~y@:E_W~>', foldspaces=True, adobe=True))
attempt('b85encode pad', lambda: base64.b85encode(b'abc', True, wrapcol=3))
attempt('z85encode pad', lambda: base64.z85encode(b'abc', pad=True))
attempt('b85decode canonical', lambda: base64.b85decode(b'W^Zq', canonical=True))

# warnings
for label, function in [
    ('b64decode altchars warns', lambda: base64.b64decode(b'+/-_', altchars=b'-_')),
    ('b64decode altchars validate warns', lambda: base64.b64decode(b'+/-_', altchars=b'-_', validate=True)),
    ('urlsafe warns', lambda: base64.urlsafe_b64decode(b'+/-_')),
    ('urlsafe slash warns', lambda: base64.urlsafe_b64decode(b'ab/_')),
]:
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter('always')
        attempt(label, function)
    for warning in caught:
        note(label, warning.category.__name__, str(warning.message), warning.filename, warning.lineno)

# str subclass overriding encode
class Text(str):
    def encode(self, *args):
        note('Text.encode', args)
        return b'Zm9v'
attempt('str subclass', lambda: base64.b64decode(Text('xx')))
class Bad(str):
    def encode(self, *args):
        raise UnicodeEncodeError('ascii', 'x', 0, 1, 'nope')
attempt('str subclass error', lambda: base64.b64decode(Bad('xx')))

# patched globals
saved = base64.binascii
class Fake:
    def __getattr__(self, name):
        def function(*args, **kwargs):
            note('fake', name, sorted(kwargs))
            return getattr(saved, name)(*args, **kwargs)
        return function
base64.binascii = Fake()
attempt('patched binascii encode', lambda: base64.b64encode(b'x'))
attempt('patched binascii decode', lambda: base64.b64decode(b'eA=='))
attempt('patched binascii b16', lambda: base64.b16encode(b'x'))
base64.binascii = saved
saved_function = binascii.b2a_base64
binascii.b2a_base64 = lambda *args, **kwargs: b'patched %r' % sorted(kwargs)
attempt('patched attribute', lambda: base64.standard_b64encode(b'x'))
attempt('patched attribute urlsafe', lambda: base64.urlsafe_b64encode(b'x'))
binascii.b2a_base64 = saved_function
saved_helper = base64._bytes_from_decode_data
base64._bytes_from_decode_data = lambda s: b'Zm9v'
attempt('patched helper', lambda: base64.b64decode('anything'))
base64._bytes_from_decode_data = saved_helper
base64.MAXLINESIZE = 8
attempt('patched MAXLINESIZE', lambda: base64.encodebytes(bytes(10)))
base64.MAXLINESIZE = 76
base64.bytes_types = (bytes,)
attempt('patched bytes_types', lambda: base64._bytes_from_decode_data(bytearray(b'x')))
base64.bytes_types = (bytes, bytearray)
saved_b64encode = base64.b64encode
base64.b64encode = lambda s: b'via global'
attempt('patched b64encode', lambda: base64.standard_b64encode(b'x'))
base64.b64encode = saved_b64encode
saved_check = base64._input_type_check
base64._input_type_check = lambda s: note('checked', type(s).__name__)
attempt('patched check', lambda: base64.decodebytes(b'Zm9v'))
base64._input_type_check = saved_check

# a second copy of the module reads its own globals, the cached one keeps reading its own
saved_module = sys.modules.pop('base64')
try:
    fresh = __import__('base64')
finally:
    sys.modules['base64'] = saved_module
note('fresh identity', fresh is base64, fresh.b64encode is base64.b64encode)
fresh.MAXLINESIZE = 4
attempt('fresh patched MAXLINESIZE', lambda: fresh.encodebytes(bytes(6)))
attempt('cached MAXLINESIZE', lambda: base64.encodebytes(bytes(6)))
fresh.b64encode = lambda s: b'fresh global'
attempt('fresh patched b64encode', lambda: fresh.standard_b64encode(b'x'))
attempt('cached b64encode', lambda: base64.standard_b64encode(b'x'))

# pickling and the file helpers
note('pickle', pickle.loads(pickle.dumps(base64.b64encode)) is base64.b64encode,
     pickle.loads(pickle.dumps(base64.encode)) is base64.encode)
source = io.BytesIO(bytes(range(100)))
target = io.BytesIO()
base64.encode(source, target)
note('encode', target.getvalue())
back = io.BytesIO()
base64.decode(io.BytesIO(target.getvalue()), back)
note('decode', back.getvalue() == bytes(range(100)))
note('maxbinsize', base64.MAXBINSIZE, base64.MAXLINESIZE)

builtins.PORT_REPORT = out
"#;

#[test]
fn the_port_reports_what_the_source_reports() {
    port_report::assert_ports_match_sources(REPORT);
}
