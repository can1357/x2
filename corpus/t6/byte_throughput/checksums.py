# tier: 6
# features: hashlib, binascii, zlib
# expect: stdout
import binascii, hashlib, zlib
blob = bytes((i * 131 + 7) & 0xff for i in range(70000))
for n in (0, 1, 3, 55, 56, 63, 64, 65, 119, 120, 127, 128, 129, 1000, 70000):
    part = blob[:n]
    c = binascii.crc32(part)
    assert c == zlib.crc32(part) == binascii.crc32(part[n // 2:], binascii.crc32(part[:n // 2]))
    print(n, c, hashlib.sha256(part).hexdigest()[:24], hashlib.sha224(part).hexdigest()[:16])
h = hashlib.sha256()
for size in (1, 63, 64, 65, 200, 7):
    h.update(blob[:size])
print(h.hexdigest(), h.copy().hexdigest() == h.hexdigest())
print(binascii.crc32(b'hello', 0xffffffff), binascii.crc32(b'', 12345), binascii.crc32(b'x', -1))
print(hashlib.sha256(b'abc').hexdigest())
print(hashlib.sha256(b'a' * 1000000).hexdigest())
