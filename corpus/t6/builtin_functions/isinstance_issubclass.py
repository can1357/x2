# tier: 6
# features: builtin_functions, builtins, isinstance_issubclass, print, isinstance, issubclass, type
# expect: stdout
class A:
    pass
class B(A):
    pass
print(isinstance(B(), A), issubclass(B, A), isinstance(True, int))
print(isinstance("x", int | str), issubclass(bool, (str, int)))
try:
    isinstance(1, [int])
except TypeError as e:
    print(type(e).__name__)
