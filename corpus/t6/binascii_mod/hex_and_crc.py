# tier: 6
# features: binascii, hex, crc32
# expect: stdout
import binascii
print(binascii.hexlify(b"\x01\xab\xff"), binascii.b2a_hex(b"abcde", "-", 2), binascii.hexlify(b"abcde", b":", -2))
print(binascii.unhexlify("01AbfF"), binascii.a2b_hex(b""))
for bad in ["abc", "zz", "0g"]:
    try:
        binascii.unhexlify(bad)
    except binascii.Error as error:
        print(repr(bad), "Error:", error)
for sep in ["::", "", 1]:
    try:
        binascii.hexlify(b"ab", sep)
    except (ValueError, TypeError) as error:
        print(type(error).__name__ + ":", error)
print(binascii.crc32(b""), binascii.crc32(b"hello"), binascii.crc32(b" world", binascii.crc32(b"hello")))
print(binascii.crc32(b"hello world"), binascii.crc_hqx(b"123456789", 0xFFFF), binascii.crc32(b"a", -1))
