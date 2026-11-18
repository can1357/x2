# tier: 6
# features: base64, binascii
# expect: stdout
import base64, binascii
blob = bytes((i * 37 + 11) & 0xff for i in range(3000))
for n in (0, 1, 2, 3, 4, 5, 6, 7, 64, 1000, 2999, 3000):
    enc = base64.b64encode(blob[:n])
    assert base64.b64decode(enc) == blob[:n]
    assert binascii.a2b_base64(enc + b'\n') == blob[:n]
    print(n, enc[-8:], len(enc), base64.urlsafe_b64encode(blob[:n])[-6:])
cases = [b'QUJD', b'QUJDRA==', b'QUJDRA=', b'QUJDRA', b'QU JD\nRA==', b'QUJD====', b'=QUJD',
         b'QUJDR', b'QU=JD', b'QUJD!!RA==', b'QUJDRA==QUJD', b'Q', b'QUI=', b'QUJ=', b'QR==']
for case in cases:
    for strict in (False, True):
        try:
            print(case, strict, binascii.a2b_base64(case, strict_mode=strict))
        except binascii.Error as e:
            print(case, strict, 'Error', e)
print(base64.b64decode(b'-_-_', altchars=b'-_'), base64.urlsafe_b64decode('AAEC_-8='))
try:
    base64.b64decode(b'QUJD*', validate=True)
except binascii.Error as e:
    print('validate', e)
print(base64.b64decode(b'QUJD*RA==') , base64.b64decode('QUJD RA=='))
print(len(base64.b64decode(base64.b64encode(blob) * 3)))
