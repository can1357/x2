# tier: 1
# features: builtins, chr, ord
# expect: stdout
for value in [0, 65, 0x10FFFF, 0x110000, -1, 2**63]:
    try:
        print(value, repr(chr(value)))
    except (ValueError, OverflowError) as error:
        print(value, type(error).__name__ + ":", error)
for value in ["a", "ab", "", b"z", bytearray(b"q"), "\U0010ffff", 5]:
    try:
        print(repr(value), ord(value))
    except TypeError as error:
        print(repr(value), "TypeError:", error)
