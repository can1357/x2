# tier: 6
# features: types
# expect: stdout
from types import MappingProxyType
a = {'x': 1}
p = MappingProxyType(a)
a['y'] = 2
print(dict(p), list(p), p.get('z', 9))
try: p['x'] = 3
except Exception as e: print(type(e).__name__)
print(p.copy(), p | {'z': 3})
