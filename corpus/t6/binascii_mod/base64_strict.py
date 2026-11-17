# tier: 6
# features: binascii, base64
# expect: stdout
import binascii
for data in [b"YWJj", b"YWJjZA==", b"YWJjZA", b"YW=Jj", b"=YWJj", b"YWJj\n", b"YWJjZA===", b"Y"]:
    for strict in (False, True):
        try:
            print(data, strict, binascii.a2b_base64(data, strict_mode=strict))
        except binascii.Error as error:
            print(data, strict, "Error:", error)
print(binascii.b2a_base64(b"\x00\xff" * 3), binascii.b2a_base64(b"", newline=False))
print(binascii.a2b_base64("YWJj"), issubclass(binascii.Error, ValueError))
try:
    binascii.a2b_base64("é")
except ValueError as error:
    print("ValueError:", error)
