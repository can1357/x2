# tier: 6
# features: py315, binascii
# expect: stdout
# binascii gained base32, base85 and ascii85 codecs plus alphabet constants.
import binascii
data = b"Hello, x2!"
b32 = binascii.b2a_base32(data)
print(b32, binascii.a2b_base32(b32))
print(binascii.b2a_base32(data, padded=False), binascii.a2b_base32(b"JBSWY3DP", padded=False))
print(binascii.b2a_base32(b"x" * 20, wrapcol=16))
hexalpha = binascii.BASE32HEX_ALPHABET
print(hexalpha, binascii.b2a_base32(b"hi", alphabet=hexalpha))
b85 = binascii.b2a_base85(data)
print(b85, binascii.a2b_base85(b85), binascii.b2a_base85(b"abc", pad=True))
z = binascii.b2a_base85(b"\x86\x4f\xd2\x6f\xb5\x59\xf7\x5b", alphabet=binascii.Z85_ALPHABET)
print(z, binascii.a2b_base85(z, alphabet=binascii.Z85_ALPHABET).hex())
a85 = binascii.b2a_ascii85(data)
print(a85, binascii.a2b_ascii85(a85))
print(binascii.b2a_ascii85(b"\0\0\0\0    "), binascii.b2a_ascii85(b"    ", foldspaces=True))
print(binascii.b2a_ascii85(b"ab", adobe=True), binascii.a2b_ascii85(b"<~@:B~>", adobe=True))
for name in sorted(n for n in dir(binascii) if n.endswith("_ALPHABET")):
    alphabet = getattr(binascii, name)
    print(name, len(alphabet), alphabet[:12])
for thunk in (lambda: binascii.a2b_base32(b"A"), lambda: binascii.a2b_base85(b"~~~~~"),
              lambda: binascii.a2b_ascii85(b"z!"), lambda: binascii.a2b_base32(b"AA======", canonical=True)):
    try:
        print(thunk())
    except (binascii.Error, ValueError) as exc:
        print(type(exc).__name__, exc)
