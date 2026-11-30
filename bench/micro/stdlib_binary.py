"""Bytes and encodings: struct, int.to_bytes, base64, hashlib, hmac, binascii, zlib, codecs, array, uuid, secrets.

Library kernels of docs/roadmap/stdlib-in-rust.md (P0, "Library rows in the micro table"):
one loop per library operation, each run once at the size in KERNELS (about 8 ms under
CPython 3.13, at most about 20 ms under x2 when the plan measured it). Each returns a value
of the operation it times; the row prints a checksum of those values.
"""

import array
import base64
import binascii
import codecs
import hashlib
import hmac
import secrets
import struct
import uuid
import zlib

S60 = "ACGT" * 15
_st = struct.Struct('<IHQ')
_b = bytes(range(256)) * 4


def struct_pack_unpack(n):
    p = _st.pack; u = _st.unpack
    for i in range(n): u(p(i, 2, 3))
    return u(p(7, 2, 3))


def struct_module_pack(n):
    for i in range(n): struct.pack('<IHQ', i, 2, 3)
    return struct.pack('<IHQ', 7, 2, 3)


def int_to_from_bytes(n):
    f = int.from_bytes
    for i in range(n): f(i.to_bytes(4, 'little'), 'little')
    return f(n.to_bytes(4, 'little'), 'little')


def base64_roundtrip(n):
    e = base64.b64encode; d = base64.b64decode
    for i in range(n // 4): d(e(_b))
    return e(_b)[-8:], d(e(_b)) == _b


def hashlib_md5_sha256_small(n):
    for i in range(n // 4): hashlib.md5(b'abc').hexdigest(); hashlib.sha256(b'abc').digest()
    return hashlib.md5(b'abc').hexdigest(), hashlib.sha256(b'abc').hexdigest()


def binascii_hex_crc(n):
    for i in range(n // 2): binascii.hexlify(b'abcdefgh'); zlib.crc32(b'abcdefgh')
    return binascii.hexlify(b'abcdefgh'), zlib.crc32(b'abcdefgh')


def zlib_roundtrip_1k(n):
    for i in range(n // 100): zlib.decompress(zlib.compress(_b))
    return zlib.decompress(zlib.compress(_b)) == _b


def codecs_encode_decode(n):
    for i in range(n // 2): codecs.decode(codecs.encode(S60, 'utf-8'), 'utf-8')
    return codecs.decode(codecs.encode(S60, 'utf-8'), 'utf-8')


def str_encode_decode(n):
    for i in range(n): S60.encode().decode()
    return S60.encode().decode()


def array_append_index(n):
    a = array.array('d', [0.0]) * 64
    for i in range(n): a[i & 63] = a[(i + 1) & 63] + 1.0
    return a[0], a[63]


def hmac_secrets(n):
    for i in range(n // 100): hmac.new(b'k', b'm', 'sha256').digest(); secrets.token_hex(8)
    return hmac.new(b'k', b'm', 'sha256').hexdigest(), len(secrets.token_hex(8))


def uuid4_str(n):
    for i in range(n // 20): str(uuid.uuid4())
    return len(str(uuid.uuid4()))


KERNELS = (
    (struct_pack_unpack, 130_000),
    (struct_module_pack, 170_000),
    (int_to_from_bytes, 200_000),
    (base64_roundtrip, 14_000),
    (hashlib_md5_sha256_small, 71_000),
    (binascii_hex_crc, 220_000),
    (zlib_roundtrip_1k, 61_000),
    (codecs_encode_decode, 66_000),
    (str_encode_decode, 200_000),
    (array_append_index, 170_000),
    (hmac_secrets, 440_000),
    (uuid4_str, 86_000),
)


def main():
    results = [kernel(n) for kernel, n in KERNELS]
    checksum = 0
    for char in repr(results):
        checksum = (checksum * 31 + ord(char)) % 1_000_000_007
    print(len(results), checksum)


main()
