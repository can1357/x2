# tier: 1
# features: int, bigint, int-boundary, loops
# expect: stdout
s = 0
step = 2**40
for _ in range(100):
    s += step
print(s, s > 2**46)
for _ in range(100):
    s -= step
print(s, s == 0)
f = 1
for k in range(1, 31):
    f *= k
print(f)
for k in range(30, 0, -1):
    f //= k
print(f)
x = 3**40
print(x, x % 1000003, -x // 7, pow(3, 40, 1000003), pow(2, -1, 7))
print(int("1" * 40), int("-0x" + "f" * 20, 16), str(2**200)[:20], len(str(2**200)))
print(bin(2**46), oct(-2**46 - 1), hex(2**64 - 1), (2**64).bit_length())
print((2**100) >> 90, (-(2**100)) >> 90, 1 << 70, (1 << 70) // (1 << 69))
print(abs(-(2**80)), -(2**80) * -(2**80) == 2**160, 2**80 - 2**80, type(2**80 - 2**80))
print(sum(range(2**20)), 2**46 * 2**46 // 2**46 == 2**46)
