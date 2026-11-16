# tier: 6
# features: types
# expect: stdout
from types import GenericAlias
x = GenericAlias(list, (int,))
print(x, x.__origin__ is list, x.__args__, x == list[int])
print(x([1, 2]))
try: isinstance([], x)
except Exception as e: print(type(e).__name__)
