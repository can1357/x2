# tier: 6
# features: abc
# expect: stdout
from abc import ABC
class A(ABC): pass
class B: pass
class C(B): pass
A.register(B)
print(issubclass(C, A), isinstance(C(), A))
print(issubclass(A, B), issubclass(B, A))
