# tier: 6
# features: enum
# expect: stdout
from enum import Enum
class E(Enum):
    A = 'alpha'
    @classmethod
    def _missing_(cls, value):
        if value == 'ALPHA': return cls.A
print(E('ALPHA') is E.A)
try: E('missing')
except Exception as e: print(type(e).__name__)
