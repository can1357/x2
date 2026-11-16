# tier: 6
# features: abc
# expect: stdout
from abc import ABC
class A(ABC):
    @classmethod
    def __subclasshook__(cls, candidate):
        if cls is A and any('run' in b.__dict__ for b in candidate.__mro__):
            return True
        return NotImplemented
class B:
    def run(self): pass
class C: pass
print(issubclass(B, A), isinstance(B(), A), issubclass(C, A))
