# tier: 4
# features: iterators
# expect: stdout
a = {'a': 1, 'b': 2}
x = iter(a)
print(next(x))
a['c'] = 3
try: next(x)
except Exception as e: print(type(e).__name__)
