# tier: 4
# features: yield_from
# expect: stdout
def g():
    yield from [1, 2]
x = g()
print(next(x))
try: x.send(9)
except Exception as e: print(type(e).__name__)
print(next(x, 'done'))
