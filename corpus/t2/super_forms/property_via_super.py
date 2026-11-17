# tier: 2
# features: super, property
# expect: stdout
class Base:
    def __init__(self):
        self._v = 1
    @property
    def value(self):
        return self._v * 10
    @value.setter
    def value(self, v):
        print("Base setter", v)
        self._v = v

class Child(Base):
    @property
    def value(self):
        return super().value + 1
    @value.setter
    def value(self, v):
        Base.value.fset(self, v * 2)

c = Child()
print(c.value)
c.value = 3
print(c.value, c._v)
try:
    super(Child, c).value = 5
except AttributeError as error:
    print("AttributeError:", error)
print(super(Child, c).value)
