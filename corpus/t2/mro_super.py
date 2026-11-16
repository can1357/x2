# tier: 2
# features: classes, mro, super, inheritance
# expect: stdout
class Base:
    def who(self):
        return ["Base"]


class Left(Base):
    def who(self):
        return ["Left"] + super().who()


class Right(Base):
    def who(self):
        return ["Right"] + super().who()


class Child(Left, Right):
    def who(self):
        return ["Child"] + super().who()


print([k.__name__ for k in Child.__mro__])
print(Child().who())
print(super(Left, Child()).who())
print(issubclass(Child, Base), isinstance(Child(), Right), Child.__bases__ == (Left, Right))


class Init:
    def __init__(self, tag):
        self.tags = [tag]


class Sub(Init):
    def __init__(self):
        super().__init__("sub")
        self.tags.append("after")


print(Sub().tags)
try:
    class Bad(Left, Child):
        pass
except TypeError as e:
    print("TypeError:", e)
print(type(Child()).__name__, Child.__qualname__, Child.who.__qualname__)
