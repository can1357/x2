# tier: 6
# features: zstd, exceptions
# expect: stdout
# _zstd argument checks and libzstd errors, with CPython's messages.
import _zstd
from _zstd import ZstdCompressor, ZstdDecompressor, ZstdDict, ZstdError


def attempt(label, action):
    try:
        result = action()
    except Exception as error:
        print(label, type(error).__name__, error)
    else:
        print(label, 'ok', result if isinstance(result, (bytes, int, bool, tuple, type(None))) else type(result).__name__)


raw = ZstdDict(b'12345678', is_raw=True)
attempt('level and options', lambda: ZstdCompressor(1, {}))
attempt('level str', lambda: ZstdCompressor('1'))
attempt('level big', lambda: ZstdCompressor(2**40))
attempt('level 23', lambda: ZstdCompressor(23))
attempt('level bool', lambda: ZstdCompressor(True).last_mode)
attempt('options list', lambda: ZstdCompressor(options=[]))
attempt('unknown key', lambda: ZstdCompressor(options={999: 1}))
attempt('window_log 100', lambda: ZstdCompressor(options={101: 100}))
attempt('str key', lambda: ZstdCompressor(options={'a': 1}))
attempt('zstd_dict int', lambda: ZstdCompressor(zstd_dict=1))
attempt('dict pair 5', lambda: ZstdCompressor(zstd_dict=(raw, 5)))
attempt('dict pair big', lambda: ZstdCompressor(zstd_dict=(raw, 2**40)))
attempt('too many', lambda: ZstdCompressor(1, None, None, 4))
attempt('keyword', lambda: ZstdCompressor(foo=1))
c = ZstdCompressor()
attempt('compress mode', lambda: c.compress(b'x', 5))
attempt('flush mode', lambda: c.flush(0))
attempt('compress str', lambda: c.compress('x'))
attempt('pledged str', lambda: c.set_pledged_input_size('x'))
attempt('pledged negative', lambda: c.set_pledged_input_size(-1))
attempt('pledged 2**64', lambda: c.set_pledged_input_size(2**64))
attempt('pledged keyword', lambda: c.set_pledged_input_size(size=3))
attempt('pledged mid-frame', lambda: (c.compress(b'abc'), c.set_pledged_input_size(3)))
attempt('decompressor options', lambda: ZstdDecompressor(options=[]))
attempt('window_log_max 5', lambda: ZstdDecompressor(options={100: 5}))
attempt('unknown d key', lambda: ZstdDecompressor(options={5: 5}))
d = ZstdDecompressor()
attempt('garbage', lambda: d.decompress(b'garbage!'))
print(d.eof, d.needs_input, d.unused_data)
d = ZstdDecompressor()
attempt('frame', lambda: d.decompress(ZstdCompressor().compress(b'hi', 2) + b'tail'))
print(d.eof, d.needs_input, d.unused_data)
attempt('after eof', lambda: d.decompress(b''))
attempt('frame info short', lambda: _zstd.get_frame_info(b'xx'))
attempt('frame size bad', lambda: _zstd.get_frame_size(b'xx'))
attempt('bounds', lambda: _zstd.get_param_bounds(100, True))
attempt('bounds bad', lambda: _zstd.get_param_bounds(5, False))
attempt('parameter types', lambda: _zstd.set_parameter_types(1, int))
attempt('subclass', lambda: type('X', (ZstdCompressor,), {}))
attempt('set constant', lambda: setattr(ZstdCompressor, 'CONTINUE', 5))
print(issubclass(ZstdError, Exception), ZstdError.__module__, ZstdCompressor.__module__)
