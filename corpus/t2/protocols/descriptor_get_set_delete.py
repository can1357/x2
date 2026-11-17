# tier: 2
# features: descriptors, dunders
# expect: stdout
class Logged:
    def __set_name__(self, owner, name):
        self.name = name
    def __get__(self, obj, owner=None):
        if obj is None:
            return f"class access {self.name}"
        return obj.__dict__.get(self.name, "unset")
    def __set__(self, obj, value):
        print("set", self.name, value)
        obj.__dict__[self.name] = value
    def __delete__(self, obj):
        print("delete", self.name)
        obj.__dict__.pop(self.name, None)

class C:
    x = Logged()
c = C()
print(c.x, C.x)
c.x = 5
c.__dict__["x"] = 99
print(c.x)
del c.x
print(c.x)
