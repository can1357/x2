//! CJK codecs and runtime source decoding, with one interpreter per test.

mod support;

use objects::dict;
use vm::{VmThread, call, function};

fn interpreter(stress: bool) -> Box<vm::Interpreter> {
    let mut interp = support::start(support::config(vm::Driver::Match, false, stress));
    let vm = interp.main_context_mut();
    builtins::install(vm).expect("builtins");
    interp
}
fn run(vm: &mut VmThread, source: &str) {
    let code = support::compile(vm, source, "<cjk>");
    let code = vm.load_code(&code).expect("code");
    let globals = dict::new(&mut vm.rt).expect("globals");
    let builtins = vm.builtins();
    let function = function::new(vm, code, globals, builtins).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn all_stateless_families_roundtrip_and_split_at_every_boundary() {
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import codecs
samples = {
 'shift_jis':'日本語', 'cp932':'日本語', 'euc_jp':'日本語',
 'shift_jis_2004':'日本語', 'euc_jis_2004':'日本語',
 'euc_jisx0213':'日本語', 'shift_jisx0213':'日本語',
 'euc_kr':'한국어', 'cp949':'한국어', 'johab':'한국어',
 'gb2312':'中文', 'gbk':'中文', 'gb18030':'中文😀',
 'big5':'中文', 'cp950':'中文', 'big5hkscs':'中文',
}
for name, sample in samples.items():
    encoded = sample.encode(name)
    assert encoded.decode(name) == sample
    for at in range(len(encoded) + 1):
        decoder = codecs.getincrementaldecoder(name)()
        assert decoder.decode(encoded[:at]) + decoder.decode(encoded[at:], True) == sample
        decoder.reset()
        assert decoder.getstate() == (b'', 0)
    encoder = codecs.getincrementalencoder(name)()
    assert encoder.encode(sample) + encoder.encode('', True) == encoded
    class Reader:
        def __init__(self, data, chunk):
            self.data, self.chunk = data, chunk
        def read(self, size=-1):
            result, self.data = self.data[:self.chunk], self.data[self.chunk:]
            return result
    for chunk in range(1, len(encoded) + 1):
        reader = codecs.getreader(name)(Reader(encoded, chunk))
        parts = []
        while True:
            part = reader.read(1)
            if not part: break
            parts.append(part)
        assert ''.join(parts) == sample
    class Writer:
        def __init__(self): self.parts = []
        def write(self, data): self.parts.append(data)
    stream = Writer()
    writer = codecs.getwriter(name)(stream)
    for character in sample: writer.write(character)
    writer.reset()
    assert b''.join(stream.parts) == encoded
assert '日本'.encode('shift_jis') == b'\x93\xfa\x96{'
assert 'か\u309a'.encode('euc_jis_2004').decode('euc_jis_2004') == 'か\u309a'
",
    );
}

/// Expected bytes and packed states come from CPython 3.14.6.
#[test]
fn stateful_iso2022_and_hz_roundtrip_split_state_and_errors() {
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import codecs, _codecs_cn, _codecs_iso2022
expected = {
 'iso2022_kr': ('a한국어\n가b', b'a\x1b$)C\x0eGQ19>n\x0f\n\x0e0!\x0fb'),
 'iso2022_jp': ('a日本語¥‾b', b'a\x1b$BF|K\\8l\x1b(J\\~\x1b(Bb'),
 'iso2022_jp_1': ('a日本語丂b', b'a\x1b$BF|K\\8l\x1b$(D0!\x1b(Bb'),
 'iso2022_jp_2': ('a日本語丂한국中文b', b'a\x1b$BF|K\\8l\x1b$(D0!\x1b$(CGQ19\x1b$BCfJ8\x1b(Bb'),
 'iso2022_jp_2004': ('aか\u309a日本\U00020089b', b'a\x1b$(Q$w\x1b$BF|K\\\x1b$(P!!\x1b(Bb'),
 'iso2022_jp_3': ('aか\u309a日本b', b'a\x1b$(O$w\x1b$BF|K\\\x1b(Bb'),
 'iso2022_jp_ext': ('a日本ｱｲb', b'a\x1b$BF|K\\\x1b(I12\x1b(Bb'),
 'hz': ('a中文~b', b'a~{VPND~}~~b'),
}
class Reader:
    def __init__(self, data, chunk):
        self.data, self.chunk = data, chunk
    def read(self, size=-1):
        result, self.data = self.data[:self.chunk], self.data[self.chunk:]
        return result
class Writer:
    def __init__(self): self.parts = []
    def write(self, data): self.parts.append(data)
for name, (sample, encoded) in expected.items():
    assert sample.encode(name) == encoded, name
    assert encoded.decode(name) == sample, name
    fresh = codecs.getincrementaldecoder(name)().getstate()
    for at in range(len(encoded) + 1):
        decoder = codecs.getincrementaldecoder(name)()
        assert decoder.decode(encoded[:at]) + decoder.decode(encoded[at:], True) == sample, (name, at)
        decoder.reset()
        assert decoder.getstate()[0] == b''
    for at in range(len(sample) + 1):
        encoder = codecs.getincrementalencoder(name)()
        head = encoder.encode(sample[:at])
        state = encoder.getstate()
        resumed = codecs.getincrementalencoder(name)()
        resumed.setstate(state)
        assert head + resumed.encode(sample[at:], True) == encoded, (name, at)
    encoder = codecs.getincrementalencoder(name)()
    assert b''.join(encoder.encode(c) for c in sample) + encoder.encode('', True) == encoded, name
    for chunk in range(1, len(encoded) + 1):
        reader = codecs.getreader(name)(Reader(encoded, chunk))
        parts = []
        while True:
            part = reader.read(1)
            if not part: break
            parts.append(part)
        assert ''.join(parts) == sample, (name, chunk)
    stream = Writer()
    writer = codecs.getwriter(name)(stream)
    for character in sample: writer.write(character)
    writer.reset()
    assert b''.join(stream.parts) == encoded, name
# Packed states: G0-G3 then flags, little-endian; the encoder's is shifted past the pending count.
assert codecs.getincrementalencoder('iso2022_jp')().getstate() == 0x424200
assert codecs.getincrementaldecoder('iso2022_jp')().getstate() == (b'', 0x424242)
assert codecs.getincrementalencoder('hz')().getstate() == 0
encoder = codecs.getincrementalencoder('iso2022_jp')()
assert encoder.encode('日') == b'\x1b$BF|' and encoder.getstate() == 0x42c200
try:
    encoder.encode('\xe9')
except UnicodeEncodeError as error:
    assert (error.start, error.end, error.reason) == (0, 1, 'illegal multibyte sequence')
else:
    raise AssertionError('unencodable character accepted')
assert encoder.getstate() == 0x42c200
encoder.reset()
assert encoder.getstate() == 0x424200
encoder = codecs.getincrementalencoder('iso2022_kr')()
assert encoder.encode('가', True) == b'\x1b$)C\x0e0!\x0f'
assert encoder.getstate() == 0xc34200
assert encoder.encode('가', True) == b'\x0e0!\x0f'
encoder = codecs.getincrementalencoder('iso2022_jp_2004')()
assert encoder.encode('か') == b'' and encoder.getstate() == 0x42428b81e303
assert encoder.encode('\u309a', True) == b'\x1b$(Q$w\x1b(B'
decoder = codecs.getincrementaldecoder('iso2022_kr')()
assert decoder.decode(b'\x1b$)C\x0e') == '' and decoder.getstate() == (b'', 0x10042c342)
decoder.reset()
assert decoder.getstate() == (b'', 0x42c342)
decoder = codecs.getincrementaldecoder('iso2022_jp_2')()
assert decoder.decode(b'\x1b.F\x1bNa\x1b.A\x1bNa') == 'α\xe1'
assert decoder.getstate() == (b'', 0x414242)
decoder = codecs.getincrementaldecoder('iso2022_jp')()
assert decoder.decode(b'\x1b&@xxxx') == '' and decoder.getstate() == (b'\x1b&@xxxx', 0x424242)
try:
    codecs.getincrementaldecoder('iso2022_jp')().decode(b'\x1b&@xxxxxxxx')
except UnicodeDecodeError as error:
    assert (error.start, error.end, error.reason) == (0, 11, 'pending buffer overflow')
else:
    raise AssertionError('pending overflow accepted')
# Error policies run through the codec state.
assert '日\xe9本'.encode('iso2022_jp', 'replace') == b'\x1b$BF|\x1b(B?\x1b$BK\\\x1b(B'
assert '日\xe9本'.encode('iso2022_jp', 'xmlcharrefreplace') == b'\x1b$BF|\x1b(B&#233;\x1b$BK\\\x1b(B'
assert '日\xe9本'.encode('iso2022_jp', 'ignore') == b'\x1b$BF|K\\\x1b(B'
assert '한\xe9'.encode('iso2022_kr', 'replace') == b'\x1b$)C\x0eGQ\x0f?'
assert b'\x1b$B\x30\x21\x80'.decode('iso2022_jp', 'replace') == '亜\ufffd'
assert b'~{\x30'.decode('hz', 'replace') == '\ufffd'
for data, name, span, reason in [
    (b'\x1b$B\x30', 'iso2022_jp', (3, 4), 'incomplete multibyte sequence'),
    (b'\x1b$Z', 'iso2022_jp', (0, 3), 'illegal multibyte sequence'),
    (b'\x80', 'hz', (0, 1), 'illegal multibyte sequence'),
    (b'~', 'hz', (0, 1), 'incomplete multibyte sequence'),
]:
    try:
        data.decode(name)
    except UnicodeDecodeError as error:
        assert (error.start, error.end) == span and error.reason == reason, (data, name)
    else:
        raise AssertionError((data, name))
# Stream adapters: a stateful writer's reset is a no-op without pending characters.
stream = Writer()
writer = codecs.getwriter('iso2022_kr')(stream)
writer.write('국'); writer.reset(); writer.write('a')
assert stream.parts == [b'\x1b$)C\x0e19', b'\x0fa']
stream = Writer()
writer = codecs.getwriter('iso2022_jp_2004')(stream)
writer.write('日か'); writer.reset(); writer.write('a')
assert stream.parts == [b'\x1b$BF|', b'$+\x1b(B', b'a']
class Counting:
    def __init__(self): self.calls, self.data = [], b'\x1b$B0!'
    def read(self, size=-1):
        self.calls.append(size)
        result, self.data = self.data[:size], self.data[size:]
        return result
source = Counting()
assert codecs.getreader('iso2022_jp')(source).read(2) == '亜'
assert source.calls == [2, 1, 1, 1]
class Text:
    def read(self, size=-1): return 'abc'
try:
    codecs.getreader('iso2022_jp')(Text()).read()
except TypeError as error:
    assert str(error) == 'stream function returned a non-bytes object (str)'
else:
    raise AssertionError('text stream accepted')
assert _codecs_cn.getcodec('hz').encode('中') == (b'~{VP~}', 1)
assert _codecs_cn.getcodec('hz').decode(b'~{VP~}') == ('中', 6)
assert _codecs_iso2022.getcodec('iso2022_kr').decode(b'\x0e') == ('', 1)
try:
    _codecs_iso2022.getcodec('hz')
except LookupError as error:
    assert str(error) == 'no such codec is supported.'
else:
    raise AssertionError('hz served by _codecs_iso2022')
",
    );
}

#[test]
fn native_errors_and_small_gc_stress() {
    let mut interp = interpreter(true);
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import _codecs_jp
codec = _codecs_jp.getcodec('shift_jis')
assert codec.encode('日本') == (b'\x93\xfa\x96{', 2)
assert codec.decode(b'\x93\xfa') == ('日', 2)
assert codec.decode(b'\xff', 'replace') == ('�', 1)
assert codec.encode('😀', 'ignore') == (b'', 1)
try:
    codec.decode(b'\x82')
except UnicodeDecodeError as error:
    assert error.start == 0 and error.end == 1
    assert error.reason == 'incomplete multibyte sequence'
else:
    raise AssertionError('truncated lead accepted')
try:
    _codecs_jp.getcodec('missing')
except LookupError as error:
    assert str(error) == 'no such codec is supported.'
",
    );
}

#[test]
fn source_file_shift_jis_uses_registry() {
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    let output = vm::source::decode(
        vm,
        b"# coding: shift_jis\nvalue = '\x93\xfa\x96{'\n",
        "encoded.py",
        frontend::lex::SourceKind::Bytes,
    )
    .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    assert_eq!(output, "# coding: shift_jis\nvalue = '日本'\n");
}
