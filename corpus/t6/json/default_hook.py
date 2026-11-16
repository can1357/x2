# tier: 6
# features: json
# expect: stdout
import json
class C:
    def __init__(self, x): self.x = x
def default(x):
    if isinstance(x, C): return {'value': x.x}
    raise TypeError()
print(json.dumps([C(3)], default=default, sort_keys=True))
try: json.dumps(C(1))
except Exception as e: print(type(e).__name__)
