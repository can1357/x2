# tier: 6
# features: base64
# expect: stdout
import base64
data = bytes(range(0, 256, 17))
for enc, dec in [(base64.b64encode, base64.b64decode), (base64.b32encode, base64.b32decode),
                 (base64.b16encode, base64.b16decode), (base64.b85encode, base64.b85decode),
                 (base64.a85encode, base64.a85decode), (base64.urlsafe_b64encode, base64.urlsafe_b64decode),
                 (base64.b32hexencode, base64.b32hexdecode)]:
    encoded = enc(data)
    print(enc.__name__, encoded, dec(encoded) == data)
print(base64.b64encode(b"\xfb\xff", altchars=b"-_"), base64.standard_b64decode("+/8="))
print(base64.encodebytes(b"x" * 60), base64.decodebytes(b"eHh4\n"))
