# tier: 2
# features: property, descriptors, attributes
# expect: stdout
class Celsius:
    def __init__(self, degrees):
        self._degrees = degrees

    @property
    def degrees(self):
        print("get")
        return self._degrees

    @degrees.setter
    def degrees(self, value):
        print("set", value)
        self._degrees = value

    @degrees.deleter
    def degrees(self):
        print("delete")
        del self._degrees


c = Celsius(5)
c.degrees += 10
print(c.degrees)
del c.degrees
print(hasattr(c, "_degrees"))


class Loud:
    def __set_name__(self, owner, name):
        self.name = name

    def __get__(self, obj, objtype=None):
        return "class access" if obj is None else f"{self.name} of {type(obj).__name__}"

    def __set__(self, obj, value):
        obj.__dict__["shadow_" + self.name] = value


class NonData:
    def __get__(self, obj, objtype=None):
        return "non-data"


class Holder:
    loud = Loud()
    quiet = NonData()


h = Holder()
h.__dict__["loud"] = "instance dict"
h.__dict__["quiet"] = "instance dict"
h.loud = 1
print(h.loud, h.quiet, Holder.loud, sorted(h.__dict__))
try:
    Celsius(1).missing
except AttributeError as e:
    print("AttributeError:", e)
