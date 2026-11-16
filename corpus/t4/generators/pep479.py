# tier: 4
# features: generators, pep479
# expect: stdout
def g():
    yield 1
    raise StopIteration(42)
x = g()
print(next(x))
try: next(x)
except RuntimeError as e: print(type(e).__name__, type(e.__cause__).__name__, e.__cause__.value)
print(next(x, 'done'))
