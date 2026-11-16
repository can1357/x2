# tier: 6
# features: json
# expect: stdout
import json
a = []
a.append(a)
try: json.dumps(a)
except Exception as e: print(type(e).__name__)
print(json.dumps({(1, 2): 3, 'ok': 4}, skipkeys=True))
try: json.dumps({(1, 2): 3})
except Exception as e: print(type(e).__name__)
try: json.dumps(float('inf'), allow_nan=False)
except Exception as e: print(type(e).__name__)
