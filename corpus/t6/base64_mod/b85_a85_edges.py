# tier: 6
# features: base64
# expect: stdout
import base64
print(base64.a85encode(b"\x00\x00\x00\x00 "), base64.a85encode(b"    ", foldspaces=True))
print(base64.a85encode(b"hello", adobe=True), base64.a85decode(b"<~BOu!rDZ~>", adobe=True))
print(base64.b85encode(b"\x00" * 3, pad=True), base64.b85decode(b"00000"))
print(base64.z85encode(b"\x86\x4f\xd2\x6f\xb5\x59\xf7\x5b"), base64.z85decode(b"HelloWorld"))
for bad in [lambda: base64.a85decode(b"~"), lambda: base64.b85decode(b"~~~~~"), lambda: base64.a85decode(b"zz!")]:
    try:
        bad()
    except ValueError as error:
        print("ValueError:", error)
