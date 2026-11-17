# tier: 6
# features: py315, zlib
# expect: stdout
# zlib.crc32_combine and adler32_combine join checksums of concatenated data.
import zlib
a, b = b"hello, ", b"world" * 50
crc = zlib.crc32_combine(zlib.crc32(a), zlib.crc32(b), len(b))
print(crc, crc == zlib.crc32(a + b))
adl = zlib.adler32_combine(zlib.adler32(a), zlib.adler32(b), len(b))
print(adl, adl == zlib.adler32(a + b))
print(zlib.crc32_combine(0, 0, 0), zlib.adler32_combine(1, 1, 0))
print(zlib.crc32_combine(zlib.crc32(b""), zlib.crc32(b"x"), 1) == zlib.crc32(b"x"))
parts = [bytes([i]) * (i + 1) for i in range(20)]
acc_crc, acc_adler = zlib.crc32(b""), zlib.adler32(b"")
for part in parts:
    acc_crc = zlib.crc32_combine(acc_crc, zlib.crc32(part), len(part))
    acc_adler = zlib.adler32_combine(acc_adler, zlib.adler32(part), len(part))
whole = b"".join(parts)
print(acc_crc == zlib.crc32(whole), acc_adler == zlib.adler32(whole))
for thunk in (lambda: zlib.crc32_combine(1, 2), lambda: zlib.crc32_combine(1, 2, -1),
              lambda: zlib.adler32_combine("a", 2, 3)):
    try:
        print(thunk())
    except (TypeError, ValueError, OverflowError) as exc:
        print(type(exc).__name__, exc)
