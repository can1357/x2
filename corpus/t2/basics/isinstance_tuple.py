# tier: 2
# features: basics
# expect: stdout
class A: pass
class B(A): pass
b = B()
print(isinstance(b, A), isinstance(b, (str, B)), isinstance(A, type))
print(issubclass(B, A), issubclass(A, B), issubclass(B, (str, A)))
