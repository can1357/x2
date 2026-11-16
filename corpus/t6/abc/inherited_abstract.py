# tier: 6
# features: abc
# expect: stdout
from abc import ABC, abstractmethod
class A(ABC):
    @abstractmethod
    def f(self): pass
class B(A): pass
class C(B):
    def f(self): return 3
print(sorted(A.__abstractmethods__), sorted(B.__abstractmethods__))
print(sorted(C.__abstractmethods__), C().f())
