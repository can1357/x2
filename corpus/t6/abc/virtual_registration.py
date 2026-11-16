# tier: 6
# features: abc
# expect: stdout
from abc import ABC
class A(ABC): pass
class B: pass
print(issubclass(B, A), isinstance(B(), A))
print(A.register(B) is B)
print(issubclass(B, A), isinstance(B(), A), A in B.__mro__)
