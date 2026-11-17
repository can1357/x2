# tier: 2
# features: dunders, operators, matmul, pow
# expect: stdout
class M:
    def __init__(self, v):
        self.v = v
    def __matmul__(self, other):
        return f"matmul({self.v},{other})"
    def __rmatmul__(self, other):
        return f"rmatmul({other},{self.v})"
    def __pow__(self, other, mod=None):
        return f"pow({self.v},{other},{mod})"
    def __rpow__(self, other):
        return f"rpow({other},{self.v})"
    def __imatmul__(self, other):
        return f"imatmul({other})"

m = M(1)
print(m @ 2, 3 @ m, m ** 2, 2 ** m, pow(m, 2, 5))
m @= 4
print(m)
try:
    pow(3, M(1), 5)
except TypeError as error:
    print("TypeError:", error)
