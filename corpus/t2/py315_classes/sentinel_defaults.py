# tier: 2
# features: py315, sentinel, descriptors
# expect: stdout
# Sentinels as defaults in descriptors and class attributes.
UNSET = sentinel("UNSET")
class Field:
    def __set_name__(self, owner, name):
        self.name = "_" + name
    def __get__(self, obj, objtype=None):
        if obj is None:
            return self
        value = getattr(obj, self.name, UNSET)
        if value is UNSET:
            raise AttributeError(f"{self.name[1:]} is unset")
        return value
    def __set__(self, obj, value):
        if value is UNSET:
            raise ValueError("cannot assign UNSET")
        setattr(obj, self.name, value)
class Rec:
    a = Field()
    b = Field()
    def __init__(self, a=UNSET):
        if a is not UNSET:
            self.a = a
r = Rec(1)
print(r.a)
try:
    r.b
except AttributeError as exc:
    print("AttributeError", exc)
try:
    r.b = UNSET
except ValueError as exc:
    print("ValueError", exc)
print(Rec.__init__.__defaults__, Rec.__init__.__defaults__[0] is UNSET)
import inspect
print(inspect.signature(Rec))
def f(x=UNSET, *, y=sentinel("Y")):
    return x
print(inspect.signature(f), f() is UNSET)
