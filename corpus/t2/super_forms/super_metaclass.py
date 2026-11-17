# tier: 2
# features: super, metaclasses
# expect: stdout
class Meta(type):
    def __new__(mcls, name, bases, ns, **kwargs):
        ns["created_by"] = "Meta"
        return super().__new__(mcls, name, bases, ns)
    def __call__(cls, *args, **kwargs):
        print("Meta.__call__", cls.__name__, args)
        return super().__call__(*args, **kwargs)

class Base(metaclass=Meta):
    def __init__(self, x):
        self.x = x

class Child(Base):
    def __init__(self, x):
        super().__init__(x * 2)

c = Child(3)
print(c.x, Child.created_by, type(Child).__name__)
