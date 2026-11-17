# tier: 1
# features: int, arithmetic, bool, int-subclass, int-boundary
# expect: stdout
# Wide ints mixed with bools, floats and int subclasses keep CPython's types and values.
class Big(int):
    def __repr__(self):
        return f"Big({int(self)})"

class Plain(int):
    pass

w = 2**63 + 5
for other in [True, False, 2**46, -(2**46) - 1, 2**64 - 1, 2.0, 0.5, -1.25]:
    r = [w + other, w - other, other - w, w * other, w < other, w == other]
    print(type(other).__name__, r, [type(x).__name__ for x in r])
print(True + (2**63 - 1), (2**64 - 1) & True, (2**64) | True, 2**63 * False)
print(2**53 + 1 == float(2**53 + 1), 2**63 == 2.0**63, float(2**64 - 1), float(-(2**63) - 1))
print(2**64 // 2.0, 2**64 / 3, (2**63 + 1) / (2**63 + 1), 2**127 / 2**64)
b = Big(2**63 - 1)
p = Plain(-(2**64))
print(b, p, int(b), int(p), type(b + 1).__name__, b + 1, p - 1, b * p)
print(type(-b).__name__, -b, abs(p), ~b, b >> 3, p << 2, b // 7, p % 1000)
print(b == 2**63 - 1, p < b, hash(b) == hash(2**63 - 1), hash(p) == hash(-(2**64)))
print(sorted([b, p, 2**63, True, 2**46, -(2**46) - 1, 0.5]))
print({2**63: "a", 2**64: "b"}[2**64], 2**63 in {2**63, 2**64}, b in {2**63 - 1})
print(Plain(2**46) + Plain(2**46), Big(3) * 2**61, isinstance(Big(2**100) - 2**100, Big))
print(divmod(b, 3), divmod(p, -7), pow(b, 2), pow(p, 3, 2**61 - 1), pow(2, 63))
print(round(2**63 + 7, -1), round(-(2**64) - 5, -1), int.from_bytes(b"\xff" * 8, "big"))
print((2**64 - 1).to_bytes(8, "little"), (-(2**63)).to_bytes(8, "big", signed=True))
