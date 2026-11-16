# tier: 6
# features: abc
# expect: stdout
from abc import ABC
class A(ABC): pass
class B(A): pass
print(A.register(B) is B)
try: B.register(A)
except Exception as e: print(type(e).__name__)
print(A.register(A) is A)
