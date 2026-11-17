# tier: 2
# features: super, slots
# expect: stdout
class Base:
    __slots__ = ("a",)
    def __init__(self, a):
        self.a = a

class Child(Base):
    __slots__ = ("b",)
    def __init__(self, a, b):
        super().__init__(a)
        self.b = b
    def total(self):
        return self.a + self.b

c = Child(1, 2)
print(c.total(), Child.__slots__, hasattr(c, "__dict__"))
try:
    c.c = 3
except AttributeError as error:
    print("AttributeError:", error)
try:
    Base(1).b = 2
except AttributeError as error:
    print("AttributeError:", error)
