# tier: 6
# features: types
# expect: stdout
from types import SimpleNamespace
print(SimpleNamespace({'x': 1}, y=2))
print(SimpleNamespace([('a', 1), ('a', 2)]))
try: SimpleNamespace(3)
except Exception as e: print(type(e).__name__)
