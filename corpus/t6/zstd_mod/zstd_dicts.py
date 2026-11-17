# tier: 6
# features: zstd, compression
# expect: stdout
# Zstandard dictionaries: training, finalizing, the three load modes, ZstdDict checks.
import _zstd
from compression import zstd
from compression.zstd import ZstdDict, ZstdCompressor, ZstdDecompressor


def attempt(label, action):
    try:
        result = action()
    except Exception as error:
        print(label, type(error).__name__, error)
    else:
        print(label, 'ok', result)


samples = [b'{"user": %d, "name": "user%d", "active": %s}' % (i, i * 7, b'true' if i % 3 else b'false')
           for i in range(400)]
trained = zstd.train_dict(samples, 1024)
print(type(trained).__name__, len(trained) <= 1024, trained.dict_id != 0, repr(trained)[:17])
again = ZstdDict(trained.dict_content)
print(again.dict_id == trained.dict_id, len(again) == len(trained.dict_content))
sample = samples[5]
for loaded in (trained, trained.as_digested_dict, trained.as_undigested_dict, trained.as_prefix):
    packed = zstd.compress(sample, zstd_dict=loaded)
    unpacked = zstd.decompress(packed, zstd_dict=loaded)
    print(len(packed) < len(sample), unpacked == sample, zstd.get_frame_info(packed).dictionary_id != 0)
plain = zstd.compress(sample)
print(len(zstd.compress(sample, zstd_dict=trained)) < len(plain))
finalized = zstd.finalize_dict(trained, samples, 2048, 3)
print(len(finalized) <= 2048, zstd.decompress(zstd.compress(sample, zstd_dict=finalized), zstd_dict=finalized) == sample)
raw = ZstdDict(b'abcdefgh' * 4, is_raw=True)
print(raw, raw.dict_id, raw.as_prefix[1], raw.as_digested_dict[0] is raw, raw.as_undigested_dict[1])
c = ZstdCompressor(zstd_dict=raw.as_prefix)
packed = c.compress(b'abcdefgh' * 8, ZstdCompressor.FLUSH_FRAME)
print(ZstdDecompressor(raw.as_prefix).decompress(packed) == b'abcdefgh' * 8)
attempt('no content', lambda: ZstdDict())
attempt('too short', lambda: ZstdDict(b'1234567'))
attempt('not a dict', lambda: ZstdDict(b'12345678'))
attempt('is_raw positional', lambda: ZstdDict(b'12345678', True))
attempt('keyword content', lambda: ZstdDict(dict_content=b'12345678'))
attempt('int content', lambda: ZstdDict(1))
attempt('train str', lambda: _zstd.train_dict('abc', (3,), 10))
attempt('train list', lambda: _zstd.train_dict(b'abc', [3], 10))
attempt('train small', lambda: _zstd.train_dict(b'abc', (3,), 10))
attempt('train zero', lambda: _zstd.train_dict(b'abc', (3,), 0))
attempt('train mismatch', lambda: _zstd.train_dict(b'abc', (2,), 10))
attempt('train negative', lambda: _zstd.train_dict(b'abc', (-1,), 10))
attempt('train float', lambda: _zstd.train_dict(b'abc', (1.5,), 10))
attempt('train arity', lambda: _zstd.train_dict(b'abc', (3,)))
attempt('pickle', lambda: __import__('pickle').dumps(raw))
