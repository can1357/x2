# tier: 6
# features: builtin_functions, builtins, object_type, object, print, type, isinstance
# expect: stdout
a = object()
b = object()
print(a is a, a is b, type(a).__name__)
C = type("C", (), {"x": 7})
print(C.__name__, C().x, isinstance(C(), C))
