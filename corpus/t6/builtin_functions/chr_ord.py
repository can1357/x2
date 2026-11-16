# tier: 6
# features: builtin_functions, builtins, chr_ord, print, ord, repr, bytearray, chr, type
# expect: stdout
for n in [0, 127, 0xD800, 0x10FFFF]:
    print(repr(chr(n)), ord(chr(n)))
print(ord(b"a"), ord(bytearray(b"b")))
for n in [-1, 0x110000]:
    try:
        chr(n)
    except ValueError as e:
        print(type(e).__name__)
