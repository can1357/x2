# tier: 1
# features: numbers, int, bigint
# expect: stdout
# &, |, ^, << and >> on multi-limb ints of both signs: two's-complement results, results one
# limb wider than either operand (-2**(64*k)), flooring right shifts that drop set bits, and
# operands and results past the inline limb limit.
values = [
    0, 1, -1, 7, -7, 2**63, -(2**63), 2**64 - 1, -(2**64), 2**64, -(2**64) + 1,
    2**127, -(2**127), 2**128 - 1, -(2**128), (2**64) * 0x12345678 - 1,
    2**192 - 1, -(2**192), -(2**300) + 12345, 3**150, -(3**150),
    2**1023 + 99, -(2**1023), 2**1100 - 7, -(2**1100), 2**64 * 2**64 * 5 + 2**64 - 3,
]
counts = [0, 1, 2, 31, 63, 64, 65, 127, 128, 129, 191, 300, 1023, 1024, 1100]

for name, op in (("and", lambda a, b: a & b), ("or", lambda a, b: a | b), ("xor", lambda a, b: a ^ b)):
    acc = 0
    for a in values:
        for b in values:
            acc = (acc * 1000003 + op(a, b)) % (2**127 - 1)
    print(name, hex(acc))

for a in (-(2**64), -(2**128), -(2**192)):
    print(a & a, a | -(2**64), a ^ 0, (a & -a) == -a)

for name, op in (("lshift", lambda a, n: a << n), ("rshift", lambda a, n: a >> n)):
    acc = 0
    for a in values:
        for n in counts:
            acc = (acc * 1000003 + op(a, n)) % (2**127 - 1)
    print(name, hex(acc))

print(-(2**128) >> 64, (-(2**128) - 1) >> 64, -(2**64 * 3 + 1) >> 1, (2**65 + 1) >> 1)
print([(-(2**k) - 1) >> k for k in (63, 64, 65, 127, 128)])
