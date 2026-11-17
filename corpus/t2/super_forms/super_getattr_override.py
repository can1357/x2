# tier: 2
# features: super, getattr
# expect: stdout
class Base:
    def __getattr__(self, name):
        return f"Base.__getattr__({name})"

class Child(Base):
    def __getattr__(self, name):
        if name.startswith("x"):
            return "child " + name
        return super().__getattr__(name)
    def __getattribute__(self, name):
        if name == "secret":
            return "intercepted"
        return super().__getattribute__(name)

c = Child()
print(c.x1, c.y2, c.secret)
c.real = 1
print(c.real)
