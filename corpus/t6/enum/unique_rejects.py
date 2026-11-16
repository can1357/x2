# tier: 6
# features: enum
# expect: stdout
from enum import Enum, unique
try:
    @unique
    class E(Enum):
        A = 1
        B = 1
except Exception as e: print(type(e).__name__)
