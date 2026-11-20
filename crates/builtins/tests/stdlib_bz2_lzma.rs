//! Native `_bz2` and `_lzma` (system libbzip2/liblzma, ADR 0049) against CPython 3.15.2:
//! module surface and messages, byte-exact bzip2 output, oracle-produced xz/alone/raw
//! streams, incremental `max_length` decoding, multi-stream input, `unused_data`, and the
//! stdlib `bz2`, `lzma` and `tarfile` modules on top.
//!
//! Budget: one Match-driver interpreter, no GC stress; about 30 KB of payload.

mod support;

use objects::{Gc, dict, intern};
use vm::{Driver, call, function};

const PROGRAM: &str = r#"import _bz2, _lzma, bz2, lzma, io, tarfile, hashlib
def raises(f, kind, message):
    try:
        f()
    except kind as error:
        assert type(error) is kind and str(error) == message, (type(error), str(error), message)
    else:
        raise AssertionError('no ' + kind.__name__ + ': ' + message)
# Surface.
assert sorted(n for n in vars(_bz2) if not n.startswith('__')) == ['BZ2Compressor', 'BZ2Decompressor']
assert _bz2.BZ2Compressor.__module__ == '_bz2' and _bz2.BZ2Compressor.__text_signature__ == '(compresslevel=9, /)'
assert _bz2.BZ2Decompressor.decompress.__text_signature__ == '($self, /, data, max_length=-1)'
assert type(vars(_bz2.BZ2Decompressor)['eof']).__name__ == 'member_descriptor'
assert type(vars(_bz2.BZ2Decompressor)['unused_data']).__name__ == 'getset_descriptor'
assert _lzma.LZMAError.__module__ == '_lzma' and _lzma.LZMAError.__doc__ == 'Call to liblzma failed.'
assert _lzma.LZMAError.__mro__[1] is Exception
assert (_lzma.FILTER_LZMA1, _lzma.FILTER_LZMA2, _lzma.CHECK_UNKNOWN, _lzma.PRESET_EXTREME, _lzma.MF_BT4) == (0x4000000000000001, 33, 16, 0x80000000, 0x14)
assert [_lzma.is_check_supported(i) for i in (0, 1, 2, 4, 10, 16)] == [True, True, False, True, True, False]
assert _lzma.LZMADecompressor.__text_signature__ == '(format=FORMAT_AUTO, memlimit=None, filters=None)'
assert _lzma.LZMACompressor.__text_signature__ is None
for cls in (_bz2.BZ2Compressor, _bz2.BZ2Decompressor, _lzma.LZMACompressor, _lzma.LZMADecompressor):
    raises(lambda: type('S', (cls,), {}), TypeError, "type '%s.%s' is not an acceptable base type" % (cls.__module__, cls.__name__))
# bz2: libbzip2 1.0.8 output is byte-exact.
data = bytes(range(256)) * 40 + b'x2' * 1000
for level, digest in ((1, '51ec306d77569cdc'), (9, '5256e8d7ea297546')):
    packed = bz2.compress(data, level)
    assert hashlib.sha256(packed).hexdigest()[:16] == digest and len(packed) == 764
    assert bz2.decompress(packed) == data
assert bz2.compress(b'small bz2').hex() == '425a6839314159265359727e6c8c000003998040001000300608102000310c0820699a9c44990f177245385090727e6c8c'
c = _bz2.BZ2Compressor(5)
chunks = [c.compress(data[i:i + 1000]) for i in range(0, len(data), 1000)] + [c.flush()]
packed = b''.join(chunks)
raises(lambda: c.compress(b'x'), ValueError, 'Compressor has been flushed')
raises(c.flush, ValueError, 'Repeated call to flush()')
d = _bz2.BZ2Decompressor()
assert (d.eof, d.needs_input, d.unused_data) == (False, True, b'')
out = d.decompress(packed[:100], 10)
assert len(out) <= 10 and d.needs_input is (len(out) < 10)
out += d.decompress(packed[100:] + b'TAIL', 5000)
assert len(out) == 5000 and not d.needs_input and not d.eof
while not d.eof:
    out += d.decompress(b'', 3000)
assert out == data and d.unused_data == b'TAIL' and d.needs_input is False
raises(lambda: d.decompress(b'x'), EOFError, 'End of stream already reached')
assert bz2.decompress(packed + packed) == data * 2
raises(lambda: bz2.decompress(packed[:-10]), ValueError, 'Compressed data ended before the end-of-stream marker was reached')
d = _bz2.BZ2Decompressor()
raises(lambda: d.decompress(b'BZh9' + b'x' * 16), OSError, 'Invalid data stream')
raises(lambda: d.decompress(b''), ValueError, 'Decompressor is unusable after a previous error')
assert (d.eof, d.needs_input) == (False, False)
raises(lambda: _bz2.BZ2Compressor(0), ValueError, 'compresslevel must be between 1 and 9')
raises(lambda: _bz2.BZ2Compressor(compresslevel=1), TypeError, 'BZ2Compressor() takes no keyword arguments')
raises(lambda: _bz2.BZ2Compressor(1, 2), TypeError, 'BZ2Compressor expected at most 1 argument, got 2')
raises(lambda: _bz2.BZ2Compressor(2 ** 40), OverflowError, 'Python int too large to convert to C int')
raises(lambda: _bz2.BZ2Decompressor(1), TypeError, 'BZ2Decompressor() takes no positional arguments')
raises(lambda: _bz2.BZ2Decompressor(x=1), TypeError, 'BZ2Decompressor() takes no keyword arguments')
raises(lambda: _bz2.BZ2Decompressor().decompress('x'), TypeError, "a bytes-like object is required, not 'str'")
# lzma: CPython-produced streams decode; x2 round trips.
xz = bytes.fromhex('fd377a585a000004e6d6b4460200210116000000742fe5a3e0013f00185d00341949ee8de9148a6aa5d6b6a5f327582c21c2a4341c28000013c7263d0053e40a000134c00200000036b1a21fb1c467fb020000000004595a')
alone = bytes.fromhex('5d00008000ffffffffffffffff00309b0a4324c8b5fed84d30820c3ac1affffff8050000')
raw = bytes.fromhex('e0002c00125d0039183cabece125c7f762e31642f9f585800000')
sha = bytes.fromhex('fd377a585a00000ae1fb0ca10200210116000000742fe5a30100027368610000d600474b1b8e50d3633c91c0cf1efc454b79c9624a43fd7de441ee71745726ab00013303a181e44d189b4b9a01000000000a595a')
chain = [{'id': lzma.FILTER_DELTA, 'dist': 2}, {'id': lzma.FILTER_LZMA2, 'preset': 1}]
assert lzma.decompress(xz) == b'hello lzma world' * 20
assert lzma.decompress(alone) == lzma.decompress(alone, lzma.FORMAT_ALONE) == b'alone data' * 5
assert lzma.decompress(raw, lzma.FORMAT_RAW, filters=chain) == b'raw data!' * 5
assert lzma.decompress(sha) == b'sha' and lzma.decompress(xz + sha) == b'hello lzma world' * 20 + b'sha'
d = _lzma.LZMADecompressor()
assert d.check == _lzma.CHECK_UNKNOWN and d.decompress(sha + b'rest') == b'sha'
assert (d.check, d.eof, d.unused_data, d.needs_input) == (_lzma.CHECK_SHA256, True, b'rest', False)
raises(lambda: d.decompress(b''), EOFError, 'Already at end of stream')
for kwargs in ({}, {'preset': 0}, {'preset': 9 | lzma.PRESET_EXTREME}, {'check': lzma.CHECK_NONE}, {'filters': chain}, {'format': lzma.FORMAT_ALONE}):
    assert lzma.decompress(lzma.compress(data, **kwargs)) == data, kwargs
assert lzma.decompress(lzma.compress(data, lzma.FORMAT_RAW, filters=chain), lzma.FORMAT_RAW, filters=chain) == data
d = _lzma.LZMADecompressor()
packed = lzma.compress(data)
assert (d.decompress(packed, 0), d.needs_input, d.eof) == (b'', False, False)
out = d.decompress(b'', 10)
assert out == data[:10] and not d.needs_input
out += d.decompress(b'')
assert out == data and d.eof
raises(lambda: lzma.decompress(packed[:40]), lzma.LZMAError, 'Compressed data ended before the end-of-stream marker was reached')
raises(lambda: lzma.decompress(packed[:20] + b'\xff' * 10 + packed[30:]), lzma.LZMAError, 'Corrupt input data')
raises(lambda: lzma.decompress(b'garbagegarbage'), lzma.LZMAError, 'Input format not supported by decoder')
raises(lambda: _lzma.LZMADecompressor(memlimit=1024).decompress(xz), lzma.LZMAError, 'Memory usage limit exceeded')
raises(lambda: _lzma.LZMACompressor(format=7), ValueError, 'Invalid container format: 7')
raises(lambda: _lzma.LZMACompressor(format=2, check=1), ValueError, 'Integrity checks are only supported by FORMAT_XZ')
raises(lambda: _lzma.LZMACompressor(check=7), lzma.LZMAError, 'Unsupported integrity check')
raises(lambda: _lzma.LZMACompressor(preset=1, filters=[]), ValueError, 'Cannot specify both preset and filter chain')
raises(lambda: _lzma.LZMACompressor(preset=-1), ValueError, 'Cannot convert negative int')
raises(lambda: _lzma.LZMACompressor(preset=2 ** 32), OverflowError, 'Python int too large for C uint32_t')
raises(lambda: _lzma.LZMACompressor(format=2, preset=10), lzma.LZMAError, 'Invalid compression preset: 10')
raises(lambda: _lzma.LZMACompressor(format=3), ValueError, 'Must specify filters for FORMAT_RAW')
raises(lambda: _lzma.LZMACompressor(1, 2, 3, 4, 5), TypeError, 'LZMACompressor() takes at most 4 arguments (5 given)')
raises(lambda: _lzma.LZMACompressor(filters=1), TypeError, "object of type 'int' has no len()")
raises(lambda: _lzma.LZMACompressor(filters={'a': 1}), TypeError, 'dict is not a sequence')
raises(lambda: _lzma.LZMACompressor(filters=[1]), TypeError, 'Filter specifier must be a dict or dict-like object')
raises(lambda: _lzma.LZMACompressor(filters=[{}]), ValueError, 'Filter specifier must have an "id" entry')
raises(lambda: _lzma.LZMACompressor(filters=[{'id': 99}]), ValueError, 'Invalid filter ID: 99')
raises(lambda: _lzma.LZMACompressor(filters=[{'id': 2 ** 64}]), OverflowError, 'Python int too large for C lzma_vli')
raises(lambda: _lzma.LZMACompressor(filters=[{'id': 3}] * 5), ValueError, 'Too many filters - liblzma supports a maximum of 4')
raises(lambda: _lzma.LZMACompressor(filters=[{'id': 33, 'foo': 1}]), ValueError, 'Invalid filter specifier for LZMA filter')
raises(lambda: _lzma.LZMACompressor(filters=[{'id': 33, 'lc': -1}]), ValueError, 'Invalid filter specifier for LZMA filter')
raises(lambda: _lzma.LZMACompressor(filters=[{'id': 33, 'preset': 10}]), lzma.LZMAError, 'Invalid compression preset: 10')
raises(lambda: _lzma.LZMACompressor(filters=[{'id': 33, 'lc': 9}]), lzma.LZMAError, 'Invalid or unsupported options')
raises(lambda: _lzma.LZMACompressor(filters=[{'id': 3, 'x': 1}]), ValueError, 'Invalid filter specifier for delta filter')
raises(lambda: _lzma.LZMACompressor(filters=[{'id': 4, 'x': 1}]), ValueError, 'Invalid filter specifier for BCJ filter')
raises(lambda: _lzma.LZMACompressor(format=2, filters=[{'id': 33}]), ValueError, 'Invalid filter chain for FORMAT_ALONE - must be a single LZMA1 filter')
raises(lambda: _lzma.LZMADecompressor(format=3, memlimit=1), ValueError, 'Cannot specify memory limit with FORMAT_RAW')
raises(lambda: _lzma.LZMADecompressor(memlimit=2 ** 64), OverflowError, 'Python int too large for C uint64_t')
raises(lambda: _lzma.LZMADecompressor(filters=[]), ValueError, 'Cannot specify filters except with FORMAT_RAW')
raises(lambda: _lzma.LZMADecompressor(0, None, None, 1), TypeError, 'LZMADecompressor() takes at most 3 arguments (4 given)')
c = _lzma.LZMACompressor()
c.flush()
raises(lambda: c.compress(b'x'), ValueError, 'Compressor has been flushed')
raises(c.flush, ValueError, 'Repeated call to flush()')
assert _lzma._encode_filter_properties({'id': lzma.FILTER_LZMA1, 'lc': 3, 'lp': 0, 'pb': 2, 'dict_size': 1 << 20}) == b']\x00\x00\x10\x00'
assert _lzma._encode_filter_properties({'id': lzma.FILTER_X86, 'start_offset': 4}) == b'\x04\x00\x00\x00'
assert _lzma._decode_filter_properties(lzma.FILTER_LZMA1, b']\x00\x00\x10\x00') == {'id': lzma.FILTER_LZMA1, 'lc': 3, 'lp': 0, 'pb': 2, 'dict_size': 1048576}
assert _lzma._decode_filter_properties(lzma.FILTER_LZMA2, b'\x08') == {'id': 33, 'dict_size': 65536}
assert _lzma._decode_filter_properties(lzma.FILTER_DELTA, b'\x02') == {'id': 3, 'dist': 3}
assert _lzma._decode_filter_properties(lzma.FILTER_X86, b'') == {'id': 4}
raises(lambda: _lzma._decode_filter_properties(lzma.FILTER_LZMA2, b'\xff'), lzma.LZMAError, 'Invalid or unsupported options')
# tarfile and the file classes on top.
buffer = io.BytesIO()
for mode in ('w:bz2', 'w:xz'):
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode=mode) as archive:
        info = tarfile.TarInfo('a.txt')
        info.size = len(data)
        archive.addfile(info, io.BytesIO(data))
    buffer.seek(0)
    with tarfile.open(fileobj=buffer, mode='r:' + mode[2:]) as archive:
        assert archive.getnames() == ['a.txt'] and archive.extractfile('a.txt').read() == data
with bz2.BZ2File(io.BytesIO(bz2.compress(data)), 'rb') as stream:
    assert stream.read(7) == data[:7] and stream.readline() and stream.tell() > 7
with lzma.LZMAFile(io.BytesIO(lzma.compress(data)), 'rb') as stream:
    assert stream.read() == data
"#;

#[test]
fn bz2_and_lzma_match_the_oracle_and_carry_the_stdlib_modules() {
    let mut interp = support::start(support::config(Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let unit = support::compile(vm, PROGRAM, "<bz2/lzma test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<dict::Dict>::exact(globals).expect("dict");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("key");
    let name = intern::intern_static(&mut vm.rt, "__main__").expect("name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("module name");
    let builtins = vm.builtins();
    let function = function::new(vm, code, globals, builtins).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}
