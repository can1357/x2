# tier: 1
# features: int, arithmetic, int-boundary
# expect: stdout
# Every operator on operands at the 2**46, 2**62, 2**63, 2**64 and 2**127 boundaries.
points = [2**46 - 1, 2**46, 2**46 + 1, 2**62, 2**63 - 1, 2**63, 2**63 + 1,
          2**64 - 1, 2**64, 2**64 + 1, 2**127 - 1, 2**127, 2**128]
values = points + [-p for p in points] + [-(2**46) - 1, 0, 1, -1, 3, -7]
small = [0, 1, 2, 3, 5, 31, 63, 64, 65, 127, 128]
rows = 0
for a in values:
    for b in values:
        line = [a + b, a - b, a * b, a & b, a | b, a ^ b, a < b, a == b, a >= b]
        if b:
            line += [a // b, a % b, divmod(a, b)]
        if rows % 97 == 0:
            print(a, b, line)
        rows += 1
        assert a + b - b == a and (a ^ b) ^ b == a
        if b:
            q, r = divmod(a, b)
            assert q * b + r == a and (r == 0 or (r < 0) == (b < 0)), (a, b)
print(rows)
for a in values:
    print(a, [a << s for s in small[:6]], [a >> s for s in small])
    print(-a, ~a, abs(a), +a, a.bit_length(), a.bit_count(), a > 0, bool(a))
for a in points:
    assert (a << 64) >> 64 == a and (-a << 70) >> 70 == -a
    assert (a * a) // a == a and (a * -a) % a == 0
print(2**63 - 1 + 1, -2**63 - 1, 2**64 - 1 & 2**63, (2**64 - 1) * (2**64 - 1))
print(2**127 - 1 + 1, -2**127 - 1, (-2**127) // -1, (-2**127) % -1)
print(2**127 * 2, 2**126 * 2, (2**127 - 1) * -1 - 1)
print(9223372036854775807 + 1, -9223372036854775808 - 1)
