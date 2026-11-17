# tier: 2
# features: super, descriptors
# expect: stdout
class Desc:
    def __get__(self, obj, owner):
        return f"get({obj is None}, {owner.__name__})"

class A:
    d = Desc()
    x = "A.x"

class B(A):
    x = "B.x"
    def show(self):
        return super().x, super().d, super(B, B).d

b = B()
print(b.show())
print(super(B, b).__thisclass__.__name__, super(B, b).__self_class__.__name__)
print(super(B, B).__self__ is B, super(B, b).__self__ is b)
