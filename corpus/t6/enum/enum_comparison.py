# tier: 6
# features: enum
# expect: stdout
from enum import Enum
class E(Enum): A = 1
class F(Enum): A = 1
print(E.A == F.A, E.A == 1)
try: print(E.A < E.A)
except Exception as e: print(type(e).__name__)
