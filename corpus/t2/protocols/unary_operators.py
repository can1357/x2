# tier: 2
# features: dunders, operators, unary
# expect: stdout
class N:
    def __init__(self, v):
        self.v = v
    def __neg__(self):
        return f"neg {self.v}"
    def __pos__(self):
        return f"pos {self.v}"
    def __invert__(self):
        return f"inv {self.v}"
    def __abs__(self):
        return f"abs {self.v}"

n = N(3)
print(-n, +n, ~n, abs(n))
print(not n)
for op, f in [("-", lambda x: -x), ("+", lambda x: +x), ("~", lambda x: ~x), ("abs", abs)]:
    try:
        f(object())
    except TypeError as error:
        print(op, "TypeError:", error)
print(-True, +False, ~True, ~-1, -(-2**63), ~2**64)
try:
    ~1.5
except TypeError as error:
    print("TypeError:", error)
