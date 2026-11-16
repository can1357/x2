# tier: 4
# features: iterators
# expect: stdout
a = {1}
x = a.__iter__()
a.add(2)
try: next(x)
except Exception as e: print(type(e).__name__)
