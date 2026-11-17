# tier: 6
# features: binascii, buffer
# expect: stdout
# binascii takes PyBUF_SIMPLE buffers: non-contiguous views raise BufferError,
# and the ASCII converters report a TypeError (test_binascii.test_c_contiguity).
import array
import binascii

view = memoryview(bytearray(b"noncontig"))[::-2]
for function in (binascii.b2a_hex, binascii.hexlify, binascii.b2a_base64, binascii.crc32,
                 binascii.crc_hqx and (lambda data: binascii.crc_hqx(data, 0)),
                 binascii.a2b_hex, binascii.a2b_base64):
    try:
        print(function(view))
    except (BufferError, TypeError) as error:
        print(type(error).__name__, error)
print(binascii.hexlify(memoryview(b"ab")), binascii.hexlify(array.array("B", [1, 2])))
print(binascii.a2b_hex(memoryview(b"6162")), binascii.crc32(memoryview(bytearray(b"x"))[::1]))
