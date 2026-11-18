# tier: 6
# features: bytes, bytearray, hex
# expect: stdout
import zlib
for unit in (b'', b'a', b'ab', b'xyz', b'0123456', bytes(range(256))):
    for count in (-3, 0, 1, 2, 3, 5, 64, 1000, 4099):
        r = unit * count
        a = bytearray(unit) * count
        m = bytearray(unit)
        m *= count
        assert r == a == m == b''.join([unit] * max(count, 0)), (unit, count)
        print(len(unit), count, len(r), zlib.crc32(r), type(a).__name__)
big = b'ab' * (3 << 20)
print(len(big), big[-4:], zlib.crc32(big))
print((bytearray(b'q') * 9).hex())
data = bytes(range(256)) * 3
h = data.hex()
print(len(h), h[:20], h[-20:], bytes.fromhex(h) == data, bytearray.fromhex(h) == data)
print(data[:6].hex(':'), data[:7].hex('-', 2), data[:7].hex(b'_', -3), data[:5].hex(' ', 0))
print(bytes.fromhex(' 01 ab\tCD\n ef '), bytes.fromhex(b'00ff'), bytearray.fromhex(memoryview(b'7a7a')))
for bad in ('0', '0g', 'zz', '012', '0 1', '\u20ac0', 'abc\u0100'):
    try:
        bytes.fromhex(bad)
    except ValueError as e:
        print('ValueError', e)
print(bytes.fromhex('41' * 5 + ' ' + '4243'), bytes.fromhex('\u3000'.strip() + '4a'))
class B(bytes):
    pass
print(type(B.fromhex('4142')).__name__, B.fromhex('4142'), B(b'xy').hex())
print(memoryview(b'\x00\x0f').hex(), bytearray(b'\xff\x10').hex())
