# tier: 6
# features: abc
# expect: stdout
from abc import ABC, abstractmethod
class A(ABC):
    @classmethod
    @abstractmethod
    def build(cls): pass
class B(A):
    @classmethod
    def build(cls): return cls.__name__
print(B.build(), sorted(B.__abstractmethods__))
try: A()
except Exception as e: print(type(e).__name__)
