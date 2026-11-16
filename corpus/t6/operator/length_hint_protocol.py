# tier: 6
# features: operator
# expect: stdout
from operator import length_hint
class C:
    def __length_hint__(self): return 4
class Bad:
    def __length_hint__(self): return -1
print(length_hint(C()), length_hint(object(), 7))
it = iter([1, 2, 3])
print(length_hint(it))
next(it)
print(length_hint(it))
try: length_hint(Bad())
except Exception as e: print(type(e).__name__)
