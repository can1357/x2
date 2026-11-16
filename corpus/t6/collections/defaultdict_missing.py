# tier: 6
# features: collections
# expect: stdout
from collections import defaultdict
calls = []
def factory():
    calls.append(1)
    return []
d = defaultdict(factory)
print(d.get('x'), 'x' in d, calls)
d['x'].append(4)
print(d['x'], calls, list(d))
d.default_factory = None
try:
    d['y']
except Exception as e:
    print(type(e).__name__)
