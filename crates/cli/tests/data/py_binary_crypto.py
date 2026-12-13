# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 %s
# STDOUT-FILE: py_binary_crypto.out

"""int.to_bytes/from_bytes across the limb boundaries, binascii's base64 and hex on str,
bytes and other buffers, compare_digest's operands and errors, and hexdigest output; the
expected output is CPython's."""

import base64
import binascii
import hashlib
import hmac
import _operator


def show(value):
    """A label for `value` without memory addresses."""
    return repr(bytes(value)) + type(value).__name__ if isinstance(value, memoryview) else repr(value)


def attempt(label, run):
    try:
        print(label, repr(run()))
    except Exception as error:
        print(label, type(error).__name__, error)


values = [0, 1, -1, 127, 128, -128, -129, 255, 256, 2**63 - 1, 2**63, -(2**63), -(2**63) - 1, 2**64 - 1, 2**64,
          2**127 - 1, 2**127, -(2**127), -(2**127) - 1, 2**128 - 1, 2**128, -(2**128), 2**200 + 12345, -(2**511),
          2**1024 + 1, -(2**1100) + 7]
for value in values:
    for length in (0, 1, 8, 16, 17, 33, 70, 140):
        for signed in (False, True):
            for order in ("big", "little"):
                label = f"to_bytes {value} {length} {signed} {order}"
                try:
                    data = value.to_bytes(length, order, signed=signed)
                except OverflowError as error:
                    print(label, "OverflowError", error)
                    continue
                back = int.from_bytes(data, order, signed=signed)
                print(label, data.hex(), back == value)
print(True.to_bytes(2, "big"), (5).to_bytes(), (-1).to_bytes(3, "little", signed=True))
for data in (b"", b"\x80", b"\xff" * 16, b"\x80" + b"\x00" * 15, b"\xff" * 17, b"\x80" + b"\x00" * 16,
             b"\x01" + b"\x00" * 31, bytes(range(128)), bytes(range(129)), b"\x00\xff" * 40):
    for order in ("big", "little"):
        print("from_bytes", data[:4].hex(), len(data), order,
              int.from_bytes(data, order), int.from_bytes(data, order, signed=True))
class Int(int):
    pass
print(type(Int.from_bytes(b"\x01" * 20, "big")).__name__, Int.from_bytes(b"\x01" * 20, "big") == int.from_bytes(b"\x01" * 20))
print(int.from_bytes(bytearray(b"\x01" * 20)), int.from_bytes([1] * 20), int.from_bytes(memoryview(b"\x02" * 18), "little"))

for source in (b"aGVsbG8gd29ybGQ=", "aGVsbG8gd29ybGQ=", bytearray(b"aGVsbG8="), memoryview(b"YQ=="), "YQ", b"Y",
               "aGVs\nbG8=", "a\u00e9", "YQ==\u0100"[:4], b"YQ=x", b"=YQ=="):
    attempt(f"a2b_base64 {show(source)}", lambda: binascii.a2b_base64(source))
    attempt(f"a2b_base64 strict {show(source)}", lambda: binascii.a2b_base64(source, strict_mode=True))
attempt("a2b_base64 int", lambda: binascii.a2b_base64(5))
for data in (b"", b"a", b"ab", b"abc", b"abcd", bytes(range(256)), bytearray(b"xyz"), memoryview(b"hello")):
    print("b2a_base64", binascii.b2a_base64(data), binascii.b2a_base64(data, newline=False, padded=False),
          binascii.b2a_base64(data, wrapcol=8), base64.urlsafe_b64encode(data), base64.b64encode(data, padded=False))
attempt("b2a_base64 alphabet", lambda: binascii.b2a_base64(b"\xfb\xff", alphabet=binascii.URLSAFE_BASE64_ALPHABET))
for source in (b"68656c6c6f", "68656C6C6F", "6", "6g", bytearray(b"00ff"), "", "zz"):
    attempt(f"unhexlify {source!r}", lambda: binascii.unhexlify(source))
print(base64.b64decode("aGVsbG8gd29ybGQ="), base64.urlsafe_b64decode("-_-_"), base64.b16encode(b"\x01\xab"), base64.b32decode("ME======"))

for pair in [(b"abc", b"abc"), (b"abc", b"abd"), (b"abc", b"ab"), ("abc", "abc"), ("abc", "abd"), ("", ""),
             (bytearray(b"x"), b"x"), (memoryview(b"x"), bytearray(b"x")), ("a" * 300, "a" * 300),
             ("a", b"a"), (b"a", "a"), (1, 2), (b"a", 1), (1, b"a"), ("\u00e9", "e"), ("\u0100", "\u0100")]:
    for function in (hmac.compare_digest, _operator._compare_digest):
        attempt(f"compare_digest {function.__module__} {show(pair[0])} {show(pair[1])}"[:90], lambda: function(*pair))

for name in ("md5", "sha1", "sha256", "sha512", "sha3_256", "blake2b"):
    for data in (b"", b"abc", b"a" * 200):
        h = hashlib.new(name, data)
        print(name, len(data), h.hexdigest() == h.digest().hex(), h.hexdigest()[:24])
print(hashlib.shake_128(b"abc").hexdigest(10), hmac.new(b"key", b"msg", "sha256").hexdigest())
print(hashlib.sha256(b"abc").hexdigest(), hashlib.sha1(b"abc").hexdigest())
