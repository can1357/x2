# tier: 2
# features: super, inheritance
# expect: stdout
class A:
    def who(self, depth=0):
        return ["A", depth]

class B(A):
    def who(self, depth=0):
        return ["B"] + super().who(depth + 1)

class C(B):
    def who(self, depth=0):
        return ["C"] + super().who(depth + 1)

print(C().who())
print(B().who(5))
print(super(C, C()).who())
print(super(B, C()).who())
