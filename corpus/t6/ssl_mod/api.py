# tier: 6
# features: ssl
# expect: stdout
# ssl module surface: enums, default contexts, option and protocol validation, error classes,
# certificate decoding and the messages OpenSSL errors produce.
import os, ssl, tempfile
from _certs import CA

print(repr(ssl.PROTOCOL_TLS_CLIENT), repr(ssl.CERT_REQUIRED), repr(ssl.TLSVersion.TLSv1_3))
print(ssl.HAS_SNI, ssl.HAS_ALPN, ssl.HAS_TLSv1_3, ssl.HAS_ECDH, ssl.HAS_NEVER_CHECK_COMMON_NAME)
ctx = ssl.create_default_context()
print(ctx.verify_mode, ctx.check_hostname, ctx.minimum_version, ctx.protocol)
print(ctx.options & ssl.OP_NO_COMPRESSION == ssl.OP_NO_COMPRESSION, ctx.verify_flags)
srv = ssl.create_default_context(ssl.Purpose.CLIENT_AUTH)
print(srv.verify_mode, srv.check_hostname, srv.protocol)
print(ssl.SSLWantReadError.__mro__[:3], issubclass(ssl.SSLCertVerificationError, ValueError))
print(str(ssl.SSLError(1, "boom")), str(ssl.SSLError("x")), ssl.SSLError(5, "msg").errno)
print(ssl.cert_time_to_seconds("May  9 00:00:00 2007 GMT"), len(ssl.RAND_bytes(7)))
der = ssl.PEM_cert_to_DER_cert(CA)
print(len(der), ssl.DER_cert_to_PEM_cert(der) == CA)
with tempfile.TemporaryDirectory() as tmp:
    path = os.path.join(tmp, "ca.pem")
    with open(path, "w") as f: f.write(CA)
    info = ssl._ssl._test_decode_cert(path)
    for key in sorted(info):
        print(key, info[key])
    for attempt in (lambda: ctx.load_cert_chain(path),
                    lambda: ctx.load_cert_chain("/nonexistent/missing.pem"),
                    lambda: ctx.load_verify_locations(cadata="garbage"),
                    lambda: ctx.load_verify_locations(cadata=b"\x30\x03\x02\x01"),
                    lambda: ctx.load_verify_locations(),
                    lambda: ssl.SSLContext(99),
                    lambda: setattr(ctx, "verify_mode", 7),
                    lambda: setattr(srv, "check_hostname", True),
                    lambda: setattr(ctx, "verify_mode", ssl.CERT_NONE),
                    lambda: ctx.set_ciphers("NOPE"),
                    lambda: ctx.wrap_bio(ssl.MemoryBIO(), ssl.MemoryBIO(), server_hostname=""),
                    lambda: ssl.MemoryBIO().write("text")):
        try:
            print("ok", attempt())
        except Exception as error:
            print(type(error).__name__, error)
ciphers = ctx.get_ciphers()  # which ones is the OpenSSL build's configuration
print(bool(ciphers), sorted(ciphers[0]), all(isinstance(c["name"], str) for c in ciphers), ctx.verify_mode)
bio = ssl.MemoryBIO()
print(bio.write(b"abc"), bio.pending, bio.read(2), bio.eof)
bio.write_eof()
print(bio.read(), bio.eof)
try:
    bio.write(b"x")
except ssl.SSLError as error:
    print(type(error).__name__, error)
