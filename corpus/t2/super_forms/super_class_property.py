# tier: 2
# features: super, classmethod, property
# expect: stdout
class Base:
    _kind = "base"
    @classmethod
    def kind(cls):
        return f"{cls.__name__}:{cls._kind}"
    @property
    def label(self):
        return f"label({self.kind()})"

class Child(Base):
    _kind = "child"
    @classmethod
    def kind(cls):
        return "child-" + super().kind()
    @property
    def label(self):
        return "child " + super().label

print(Child.kind(), Child().label, Base().label)
print(super(Child, Child).kind(), super(Child, Child()).label)
