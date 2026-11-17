# tier: 6
# features: py315, base64
# expect: stdout
# base64 encoders accept padded= and wrapcol= keywords in 3.15.
import base64
data = b"any carnal pleasure."
print(base64.b64encode(data), base64.b64encode(data, padded=False))
print(base64.b64encode(data * 3, wrapcol=20))
print(base64.urlsafe_b64encode(b"\xfb\xff", padded=False))
print(base64.b32encode(b"abcd"), base64.b32encode(b"abcd", padded=False))
print(base64.b32hexencode(b"abcd", wrapcol=4))
print(base64.b85encode(b"hello", wrapcol=3), base64.a85encode(b"hello", wrapcol=3))
print(base64.b64decode(b"YWJj"), base64.b64decode(b"YWI", padded=False))
print(base64.b32decode(b"MFRGGZA", padded=False))
for thunk in (lambda: base64.b64decode(b"YWI"), lambda: base64.b64decode(b"YW==", canonical=True),
              lambda: base64.b64decode(b"Y W J j", ignorechars=b" "), lambda: base64.b64decode(b"YWJj\n", validate=True)):
    try:
        print(thunk())
    except (ValueError, TypeError) as exc:
        print(type(exc).__name__, exc)
print(base64.z85encode(b"\x86\x4f\xd2\x6f"), base64.z85decode(b"HelloWorld"))
