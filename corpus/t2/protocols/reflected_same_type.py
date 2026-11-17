# tier: 2
# features: dunders, reflected, operators
# expect: stdout
class A:
    def __radd__(self, other):
        return "A.radd"
    def __rsub__(self, other):
        return "A.rsub"

try:
    A() + A()
except TypeError as error:
    print("TypeError:", error)
print(1 + A(), "s" - A() if False else 2 - A())
class B(int):
    def __radd__(self, other):
        return "B.radd"
print(1 + B(5), B(5) + 1, True + B(0))
class C(str):
    def __radd__(self, other):
        return "C.radd"
print("x" + C("y"), C("y") + "x")
