"""Leaf declarations of zlib and binascii (ADR 0223): checksums, hex and base64 in hot
loops, a raising decoder inside a trace, and arguments outside the declared kinds."""

import binascii
import zlib


def checksums(n):
    data = b"hello world" * 3
    crc = adler = hqx = 0
    for _ in range(n):
        crc = zlib.crc32(data, crc)
        adler = zlib.adler32(data, adler)
        hqx = binascii.crc_hqx(data, hqx)
        crc = binascii.crc32(data, crc)
    return crc, adler, hqx


def codecs(n):
    total = errors = 0
    inputs = [b"\x01\x02\xff" + bytes([i]) for i in range(256)]
    for i in range(n):
        encoded = binascii.hexlify(inputs[i % 256])
        total += len(encoded) + binascii.unhexlify(encoded)[3]
        total += len(binascii.b2a_base64(encoded)) + len(binascii.a2b_base64("AQL/"))
        total += len(binascii.b2a_hex(b"ab")) + binascii.a2b_hex("0a0b")[1]
        if i % 100 == 0:
            try:
                binascii.unhexlify("abc")
            except binascii.Error:
                errors += 1
    return total, errors


def outside_the_kinds():
    out = []
    for value in [b"x" * 6000, bytearray(b"abc"), memoryview(b"abc")]:
        out.append(zlib.crc32(value))
        out.append(zlib.adler32(value, 2**40))
    out.append(binascii.hexlify(b"abc", "-"))
    out.append(binascii.crc32(b"abc", -1))
    return out


print(checksums(3000))
print(codecs(3000))
print(outside_the_kinds())
