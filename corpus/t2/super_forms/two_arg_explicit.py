# tier: 2
# features: super, inheritance
# expect: stdout
class Base:
    def greet(self):
        return f"Base.greet({type(self).__name__})"
    @classmethod
    def make(cls):
        return f"Base.make({cls.__name__})"

class Mid(Base):
    def greet(self):
        return "Mid>" + super(Mid, self).greet()

class Leaf(Mid):
    def greet(self):
        return "Leaf>" + super(Mid, self).greet()
    @classmethod
    def make(cls):
        return "Leaf>" + super(Leaf, cls).make()

print(Leaf().greet())
print(Mid().greet())
print(Leaf.make())
print(super(Leaf, Leaf).make())
print(super(Mid, Leaf()).greet())
