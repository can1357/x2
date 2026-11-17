# tier: 2
# features: dunders, reflected, operators
# expect: stdout
class Base:
    def __add__(self, other):
        return "Base.add"
    def __radd__(self, other):
        return "Base.radd"
    def __lt__(self, other):
        return "Base.lt"
    def __gt__(self, other):
        return "Base.gt"

class Derived(Base):
    def __radd__(self, other):
        return "Derived.radd"
    def __gt__(self, other):
        return "Derived.gt"

class Unrelated(Base):
    pass

print(Base() + Derived())
print(Derived() + Base())
print(Base() < Derived())
print(Base() + Unrelated())
print(1 + Derived())
i = 0
while Base() < Derived() == "Derived.gt" and i < 2:
    print("loop", i)
    i += 1
