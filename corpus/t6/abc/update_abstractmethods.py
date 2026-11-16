# tier: 6
# features: abc
# expect: stdout
from abc import ABC, abstractmethod, update_abstractmethods
class A(ABC):
    @abstractmethod
    def f(self): pass
A.f = lambda self: 9
try: A()
except Exception as e: print(type(e).__name__)
print(update_abstractmethods(A) is A, A().f())
