//! Native `_codecs` and real stdlib codec integration, probed with CPython 3.14.6.

mod support;

use objects::dict::Dict;
use objects::{Gc, dict, intern};
use vm::{VmThread, call, function};

fn interpreter() -> Box<vm::Interpreter> {
    let mut interp = support::start(support::config(vm::Driver::Match, false, true));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm::import::register_native(vm, "_codecs", builtins::stdlib::codecs::init);
    builtins::stdlib::codecs::install_hooks(vm);
    interp
}

fn run(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<codec test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::exact(globals).expect("dict");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("name key");
    let name = intern::intern_static(&mut vm.rt, "__main__").expect("name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("module name");
    let function = function::new(vm, code, globals, vm.builtins()).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn memoryview_pins_resizing_and_decodes_its_bytes() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import _codecs
a = bytearray(b'abc')
view = memoryview(a)
assert _codecs.ascii_decode(view) == ('abc', 3)
operations = [
    lambda: a.append(65), lambda: a.extend(b'x'), lambda: a.insert(0, 65),
    lambda: a.pop(), lambda: a.remove(97), lambda: a.clear(),
    lambda: a.__delitem__(slice(0, 1)), lambda: a.__setitem__(slice(0, 1), b'zz'),
    lambda: a.__iadd__(b'x'), lambda: a.__imul__(2), lambda: a.resize(4),
]
for operation in operations:
    try:
        operation()
    except BufferError as error:
        assert str(error) == 'Existing exports of data: object cannot be re-sized'
    else:
        raise AssertionError('resize escaped the live export')
assert a == b'abc'
a[0] = 90
a.extend(b'')
a.resize(3)
a *= 1
assert view[0] == 90
view.release()
a.append(65)
assert a == b'ZbcA'
",
    );
}

#[test]
fn bytes_operations_accept_contiguous_buffers() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
for cls in (bytes, bytearray):
    def view(data): return memoryview(data)
    assert cls(view(b'abc')) == b'abc'
    assert cls(b'-').join([b'a', bytearray(b'b'), view(b'c')]) == b'a-b-c'
    assert cls(b'ab') + view(b'c') == b'abc'
    assert cls(b'abc').find(view(b'b')) == 1
    assert cls(b'abc').index(view(b'b')) == 1
    assert cls(b'abcb').count(view(b'b')) == 2
    assert cls(b'abc').startswith(view(b'ab'))
    assert cls(b'abc').endswith(view(b'bc'))
    assert cls(b'abc').replace(view(b'b'), view(b'X')) == b'aXc'
    assert cls(b'a-b').split(view(b'-')) == [b'a', b'b']
    assert cls(b'a-b').partition(view(b'-')) == (b'a', b'-', b'b')
    assert cls(b'xabcx').strip(view(b'x')) == b'abc'
    assert cls(b'abc').removeprefix(view(b'a')) == b'bc'
    assert view(b'b') in cls(b'abc')
    table = cls.maketrans(view(b'ab'), view(b'XY'))
    assert cls(b'abc').translate(view(table), view(b'c')) == b'XY'
    assert cls(b'abc') == view(b'abc')
a = bytearray(b'a')
a += memoryview(b'b')
a.extend(memoryview(b'c'))
a[1:2] = memoryview(b'XY')
assert a == b'aXYc'
assert bytes(memoryview(b'abc')[::2]) == b'ac'
separator = memoryview(b'-')
assert bytes(b'a-b').partition(separator)[1] is separator
assert bytearray(b'a-b').partition(separator)[1] == b'-'
",
    );
}

#[test]
fn real_codecs_and_encodings_import_and_support_everyday_encodings() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import codecs
import encodings
import _codecs
assert sorted(vars(_codecs)) == ['__doc__', '__loader__', '__name__', '__package__', '__spec__', '_normalize_encoding', '_unregister_error', 'ascii_decode', 'ascii_encode', 'charmap_build', 'charmap_decode', 'charmap_encode', 'decode', 'encode', 'escape_decode', 'escape_encode', 'latin_1_decode', 'latin_1_encode', 'lookup', 'lookup_error', 'raw_unicode_escape_decode', 'raw_unicode_escape_encode', 'readbuffer_encode', 'register', 'register_error', 'unicode_escape_decode', 'unicode_escape_encode', 'unregister', 'utf_16_be_decode', 'utf_16_be_encode', 'utf_16_decode', 'utf_16_encode', 'utf_16_ex_decode', 'utf_16_le_decode', 'utf_16_le_encode', 'utf_32_be_decode', 'utf_32_be_encode', 'utf_32_decode', 'utf_32_encode', 'utf_32_ex_decode', 'utf_32_le_decode', 'utf_32_le_encode', 'utf_7_decode', 'utf_7_encode', 'utf_8_decode', 'utf_8_encode']
assert codecs.lookup('UTF--8').name == 'utf-8'
assert 'é'.encode('cp1252') == b'\xe9'
assert b'\xe9\xa4'.decode('latin9') == 'é€'
assert codecs.encode('é', 'latin9') == b'\xe9'
assert b'\xe9'.decode('latin-9') == '\xe9'
assert codecs.decode(b'\xa4', 'iso-8859-15') == '€'
assert codecs.getencoder('utf-8')('😀') == (b'\xf0\x9f\x98\x80', 1)
assert list(codecs.iterencode(['é', '😀'], 'utf-8')) == [b'\xc3\xa9', b'\xf0\x9f\x98\x80']
assert list(codecs.iterdecode([b'\xe2', b'\x82\xac'], 'utf-8')) == ['€']
",
    );
}

#[test]
fn custom_registry_normalization_caching_and_unregister() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
import codecs, _codecs, encodings
seen = []
def encoder(value, errors='strict'): return (b'encoded', len(value))
def decoder(value, errors='strict'): return ('decoded', len(value))
def search(name):
    seen.append(name)
    if name == 'custom_name':
        return codecs.CodecInfo(encoder, decoder, name=name)
codecs.register(search)
entry = codecs.lookup('Custom_Name')
assert codecs.lookup('CUSTOM_name') is entry
assert seen == ['custom_name']
try:
    codecs.lookup(' Custom--Name ')
except LookupError as error:
    assert str(error) == 'unknown encoding:  Custom--Name '
else:
    raise AssertionError('3.15 keeps hyphens and turns spaces into hyphens')
assert seen == ['custom_name', '-custom--name-']
try:
    codecs.lookup('A\tB\xc0')
except LookupError:
    pass
assert seen[-1] == 'a\tb\xc0'
assert _codecs._normalize_encoding('  latin 1 ') == 'latin_1'
assert _codecs._normalize_encoding(encoding='x--Y__z') == 'x_Y_z'
assert _codecs._normalize_encoding('ab\xe9cd\u0661') == 'ab_cd'
assert _codecs._normalize_encoding('x\x00y') == 'x'
assert _codecs._normalize_encoding('..A..') == '..A..'
for args, kwargs, kind, message in [
    ((b'x',), {}, TypeError, "_normalize_encoding() argument 'encoding' must be str, not bytes"),
    ((None,), {}, TypeError, "_normalize_encoding() argument 'encoding' must be str, not None"),
    ((), {}, TypeError, "_normalize_encoding() missing required argument 'encoding' (pos 1)"),
    (('a', 'b'), {}, TypeError, '_normalize_encoding() takes at most 1 argument (2 given)'),
    (('a\udc80',), {}, UnicodeEncodeError, "'utf-8' codec can't encode character '\\udc80' in position 1: surrogates not allowed"),
]:
    try:
        _codecs._normalize_encoding(*args, **kwargs)
    except kind as error:
        assert str(error) == message, (str(error), message)
    else:
        raise AssertionError(args)
assert encodings.normalize_encoding('My Codec-X') == 'My_Codec_X'
assert 'hello'.encode('Custom_Name') == b'encoded'
assert b'hello'.decode('custom_name') == 'decoded'
assert codecs.encode('hello', 'CUSTOM_NAME') == b'encoded'
codecs.unregister(search)
try:
    codecs.lookup('custom_name')
except LookupError as error:
    assert str(error) == 'unknown encoding: custom_name'
else:
    raise AssertionError('unregistered codec remained cached')
def broken(name): return ('bad',)
codecs.register(broken)
try:
    codecs.lookup('wrong-tuple')
except TypeError as error:
    assert str(error) == 'codec search functions must return 4-tuples'
finally:
    codecs.unregister(broken)
"#,
    );
}

#[test]
fn low_level_consumed_counts_and_endianness() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
import _codecs as c
assert c.utf_8_decode(b'a\xe2\x82') == ('a', 1)
assert c.utf_16_le_decode(b'a\x00\x00\xd8') == ('a', 2)
assert c.utf_32_le_decode(b'a\x00\x00\x00xx') == ('a', 4)
assert c.utf_16_ex_decode(b'\xff\xfea\x00') == ('a', 4, -1)
assert c.utf_16_ex_decode(b'\xfe\xff\x00a') == ('a', 4, 1)
assert c.utf_32_ex_decode(b'\x00\x00\xfe\xff\x00\x00\x00a') == ('a', 8, 1)
assert c.utf_16_encode('a', None, 1) == (b'\x00a', 1)
assert c.utf_32_encode('a', None, -1) == (b'a\x00\x00\x00', 1)
assert c.unicode_escape_decode(b'prefix\\u12', None, False) == ('prefix', 6)
assert c.raw_unicode_escape_decode(b'prefix\\U0001', None, False) == ('prefix', 6)
assert c.readbuffer_encode('é') == (b'\xc3\xa9', 2)
assert c.escape_decode(b'\\x41\\400\\q') == (b'A\x00\\q', 10)
assert c.escape_encode(b"'\xff\n") == (b"\\'\\xff\\n", 3)
"#,
    );
}

#[test]
fn incremental_utf16_utf32_and_escape_codecs() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import codecs
for encoding, parts in [('utf-16', [b'\xff', b'\xfe=', b'\xd8\x00', b'\xde']), ('utf-32', [b'\xff\xfe', b'\x00\x00\x00', b'\xf6\x01\x00'])]:
    decoder = codecs.getincrementaldecoder(encoding)()
    result = ''.join(decoder.decode(part) for part in parts)
    result += decoder.decode(b'', final=True)
    assert result == '😀'
    decoder.reset()
    state = decoder.getstate()
    assert state == (b'', 2)
decoder = codecs.getincrementaldecoder('unicode_escape')()
assert decoder.decode(b'\\u12') == ''
assert decoder.getstate() == (b'\\u12', 0)
assert decoder.decode(b'34', final=True) == '\u1234'
encoder = codecs.getincrementalencoder('utf-16')()
assert encoder.encode('a') == b'\xff\xfea\x00'
assert encoder.encode('b', final=True) == b'b\x00'
",
    );
}

#[test]
fn utf7_direct_shift_surrogates_and_incremental_rollback() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import _codecs as c
import codecs
assert c.utf_7_encode('A+é😀\\~') == (b'A+-+AOnYPd4AAFwAfg-', 6)
assert c.utf_7_decode(b'+IKw-', 'strict', True) == ('€', 5)
assert c.utf_7_decode(b'pre+IK') == ('pre', 3)
assert c.utf_7_decode(b'+2AA-', 'strict', True) == ('\ud800', 5)
assert c.utf_7_decode(b'+A-', 'replace', True) == ('�', 3)
decoder = codecs.getincrementaldecoder('utf-7')()
assert decoder.decode(b'+IK') == ''
assert decoder.decode(b'w-', final=True) == '€'
",
    );
}

#[test]
fn charmap_build_arbitrary_mappings_and_unicode_expansions() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import _codecs as c
mapping = c.charmap_build(''.join(map(chr, range(256))))
assert type(mapping).__name__ == 'EncodingMap'
assert mapping.size() == 335
assert c.charmap_encode('aé', 'strict', mapping) == (b'a\xe9', 2)
assert c.charmap_build('aba') == {97: 2, 98: 1}
assert c.charmap_decode(b'abz', 'replace', {97: 'xy', 98: 0x1f600}) == ('xy😀�', 3)
assert c.charmap_encode('ab', 'strict', {97: b'XY', 98: 0}) == (b'XY\x00', 2)
class Mapping:
    def __getitem__(self, key):
        if key == 65: return 'OK'
        raise KeyError(key)
assert c.charmap_decode(b'AB', 'ignore', Mapping()) == ('OK', 2)
try:
    c.charmap_encode('a', 'strict', {97: 256})
except TypeError as error:
    assert str(error) == 'character mapping must be in range(256)'
else:
    raise AssertionError('out of range mapping accepted')
",
    );
}

#[test]
fn builtin_error_handlers_and_custom_resume_positions() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
import codecs
import _codecs
error = UnicodeEncodeError('ascii', 'é😀', 0, 2, 'bad')
assert codecs.replace_errors(error) == ('??', 2)
assert codecs.xmlcharrefreplace_errors(error) == ('&#233;&#128512;', 2)
assert codecs.backslashreplace_errors(error) == ('\\xe9\\U0001f600', 2)
assert codecs.namereplace_errors(error) == ('\\N{LATIN SMALL LETTER E WITH ACUTE}\\N{GRINNING FACE}', 2)
assert codecs.lookup_error('surrogateescape')(UnicodeDecodeError('ascii', b'\xffA', 0, 2, 'bad')) == ('\udcff', 1)
assert codecs.lookup_error('surrogatepass')(UnicodeEncodeError('utf-16-le', '\ud800', 0, 1, 'bad')) == (b'\x00\xd8', 1)
seen = []
def handle(error):
    seen.append((error.encoding, error.object, error.start, error.end, error.reason))
    return ('X', error.end)
codecs.register_error('custom-test', handle)
assert 'é!'.encode('ascii', 'custom-test') == b'X!'
assert b'\xff!'.decode('ascii', 'custom-test') == 'X!'
assert seen[0][:4] == ('ascii', 'é!', 0, 1)
assert seen[1][:4] == ('ascii', b'\xff!', 0, 1)
assert _codecs._unregister_error('custom-test') is True
assert _codecs._unregister_error('custom-test') is False
try:
    _codecs._unregister_error('strict')
except ValueError as error:
    assert str(error) == "cannot un-register built-in error handler 'strict'"
"#,
    );
}

#[test]
fn decoding_callbacks_cannot_resize_exporter() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import codecs
for mutation in ('clear', 'extend'):
    data = bytearray(b'\xff')
    def handler(error):
        if mutation == 'clear':
            data.clear()
        else:
            data.extend(b'x' * 4096)
        return ('X', error.end)
    codecs.register_error('resize-exporter', handler)
    for operation in (lambda: data.decode('ascii', 'resize-exporter'), lambda: str(data, 'ascii', 'resize-exporter')):
        try:
            operation()
        except BufferError as error:
            assert str(error) == 'Existing exports of data: object cannot be re-sized'
        else:
            raise AssertionError('resize escaped')
        assert data == b'\xff'
",
    );
}

/// Normalized names key the registry directly; other spellings, `str` subclasses and the
/// decoders' borrowed exact `bytes` keep CPython's results.
#[test]
fn lookup_spellings_share_one_codec_and_decoders_take_any_buffer() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import codecs, _codecs
class S(str): pass
assert codecs.lookup('UTF-8') is codecs.lookup('utf-8') is codecs.lookup(S('utf-8')) is codecs.lookup('Utf 8')
assert codecs.encode('\xe9', 'Latin 1') == b'\xe9' and codecs.decode(b'\xe9', S('latin-1')) == '\xe9'
for name, message in [('no such codec', 'unknown encoding: no such codec'), ('NOPE', 'unknown encoding: NOPE')]:
    try: codecs.lookup(name)
    except LookupError as e: assert str(e) == message, e
    else: raise AssertionError
try: codecs.lookup('utf\0-8')
except ValueError as e: assert str(e) == 'embedded null character', e
else: raise AssertionError
data = b'h\xc3\xa9'
assert _codecs.utf_8_decode(data) == _codecs.utf_8_decode(bytearray(data)) == _codecs.utf_8_decode(memoryview(data)) == ('h\xe9', 3)
assert _codecs.utf_8_decode(b'a\xe2\x82') == ('a', 1) and codecs.decode(b'\xff', 'utf-8', 'replace') == '\ufffd'
",
    );
}

#[test]
fn decoding_callbacks_observe_full_incremental_input_and_can_replace_it() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import _codecs
import codecs
seen = []
def handle(error):
    seen.append(error.object)
    error.object = b'ab'
    return ('X', 1)
codecs.register_error('replace-input', handle)
assert _codecs.utf_8_decode(b'\xff\xe2\x82', 'replace-input', False) == ('Xb', 2)
assert seen == [b'\xff\xe2\x82']
",
    );
}
