# tier: 1
# features: int, arithmetic, int-boundary
# expect: stdout
# The immediate int range is [-2**46, 2**46 - 1]; results must cross it exactly.
top = 2**46 - 1
bottom = -2**46
print(top, bottom)
print(top + 1, top + 1 - 1, (top + 1) - 1 == top)
print(bottom - 1, bottom - 1 + 1 == bottom)
print(-bottom, -bottom - 1 == top)
print(top * 2, top * -2, bottom * -1)
print(2**23 * 2**23, 2**23 * 2**23 - 1)
print(top // 7, top % 7, bottom // 7, bottom % 7)
print(abs(bottom), abs(bottom) - 1 == top)
x = top
x += 1
x -= 1
print(x == top, type(x).__name__)
print((top + 1) // 2 == 2**45, (bottom - 1) >> 1)
print(top << 1, bottom << 1, (top << 1) >> 1 == top)
print(hash(2**46) == hash(2**46 + 0), hash(-1), hash(-2))
print(top & bottom, top | bottom, top ^ bottom, ~top, ~bottom)
