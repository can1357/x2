# tier: 2
# features: super, scoping
# expect: stdout
class A:
    def f(self):
        return "A.f"

class B(A):
    def f(self):
        super = lambda: "shadow"
        return super()

class C(A):
    def f(self):
        return __class__.__name__ + ":" + super().f()

print(B().f())
print(C().f())

class D(A):
    def f(self):
        s = super
        return s().f()

try:
    print(D().f())
except RuntimeError as error:
    print("RuntimeError:", error)
