# tier: 6
# features: builtin_functions, builtins, attributes, setattr, print, delattr, getattr, hasattr, sorted, vars, dir, type
# expect: stdout
class A:
    pass
a = A()
setattr(a, "x", 3)
print(getattr(a, "x"), getattr(a, "y", 4), hasattr(a, "x"))
print(sorted(vars(a)), sorted(name for name in dir(a) if not name.startswith("__")))
delattr(a, "x")
print(hasattr(a, "x"), vars(a))
try:
    delattr(a, "x")
except AttributeError as e:
    print(type(e).__name__)
