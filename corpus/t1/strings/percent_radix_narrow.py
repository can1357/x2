# tier: 1
# features: strings, str, formatting
# expect: stdout
# `%x`, `%X` and `%o` of ints with widths and the `-`/`0` flags, mixed with `%s`/`%d`, against
# negative numbers, zero, large immediates, big ints, bools, the `#` flag and Latin-1 or wide
# templates (the narrow fast path and the general interpolator must agree).

values = [0, 1, 9, 10, 15, 16, 255, -1, -255, 2**40, -(2**46), 2**62, 2**64 + 5, True, False]
for spec in ["%x", "%X", "%o", "%04x", "%-6x|", "%06X", "%5o", "%#x", "%#o", "%+x", "% x", "%.3x"]:
    print(spec, [spec % v for v in values])
print("\\u%04x" % 7, "\\u%04x" % 31, "caf\xe9 %x" % 254, "\u20ac %X" % 254)
print("%s/%02d/%s:%x:%o" % ("a", 5, "b", 171, 9), "%x%%%X" % (10, 11))
print([("%x" % i, "%o" % i) for i in range(-3, 20)])
try:
    print("%x" % 1.5)
except TypeError as exc:
    print("TypeError", exc)
try:
    print("%x %x" % (1,))
except TypeError as exc:
    print("TypeError", exc)
