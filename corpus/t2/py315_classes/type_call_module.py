# tier: 2
# features: type, module
# expect: stdout
# type(name, bases, ns) without __module__ takes the caller's __name__ (type_new_set_module);
# an explicit __module__ wins; metaclasses called from native code get it too.
X = type("X", (), {})
print(X.__module__, repr(X))
Y = type("Y", (), {"__module__": "elsewhere"})
print(Y.__module__, repr(Y))
class Meta(type):
    pass
Z = Meta("Z", (), {})
print(Z.__module__, repr(Z))
ns = {"__name__": "fake_module"}
exec("W = type('W', (), {})", ns)
print(ns["W"].__module__)
bare = {}
exec("V = type('V', (), {})", bare)
print(getattr(bare["V"], "__module__", "missing"))
import ctypes
print(repr(ctypes.c_int * 2), repr(ctypes.POINTER(ctypes.c_double)))
