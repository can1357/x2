# tier: 2
# features: inheritance, mro
# expect: stdout
class A:
    def __init__(self, x): self.x = x
class B(A): pass
print(B(42).x)
