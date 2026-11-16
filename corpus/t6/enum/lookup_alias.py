# tier: 6
# features: enum
# expect: stdout
from enum import Enum
class E(Enum):
    A = 1
    B = 2
    C = 1
print(E(1) is E.A, E['C'] is E.A)
print([(x.name, x.value) for x in E])
print(list(E.__members__), E.C.name)
for x in [0, 'A']:
    try: E(x)
    except Exception as e: print(type(e).__name__)
