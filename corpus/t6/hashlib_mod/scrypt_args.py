# tier: 6
# features: hashlib, exceptions
# expect: stdout
# hashlib.scrypt argument conversion: n, r, p as C unsigned long, maxmem and dklen as C long,
# then the range checks, in CPython's order and with its messages.
import hashlib

cases = [dict(n=-1), dict(n=1 << 64), dict(n=1 << 63), dict(n=3), dict(n=2.0), dict(r=-1),
         dict(r=1 << 64), dict(r=0), dict(p=0), dict(p=1 << 30), dict(maxmem=1 << 64),
         dict(maxmem=1 << 63), dict(maxmem=-1), dict(maxmem=1 << 31), dict(maxmem=1024),
         dict(dklen=1 << 64), dict(dklen=-(1 << 64)), dict(dklen=0), dict(dklen=1 << 31),
         dict(n=True), dict(dklen=16), dict(n=4, r=1, p=2, dklen=8)]
for kwargs in cases:
    arguments = dict(salt=b"salt", n=2, r=8, p=1) | kwargs
    try:
        print(kwargs, hashlib.scrypt(b"password", **arguments).hex())
    except Exception as error:
        print(kwargs, type(error).__name__, error)
for bad in (dict(), dict(salt=b"s"), dict(salt=b"s", n=2, r=8)):
    try:
        hashlib.scrypt(b"password", **bad)
    except TypeError as error:
        print(error)
