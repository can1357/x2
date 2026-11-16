# tier: 6
# features: abc
# expect: stdout
from abc import ABC, abstractmethod
class A(ABC):
    @property
    @abstractmethod
    def value(self): pass
class B(A): pass
try: B()
except Exception as e: print(type(e).__name__)
class C(A):
    @property
    def value(self): return 7
print(C().value)
