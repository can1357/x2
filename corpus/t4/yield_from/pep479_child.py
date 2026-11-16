# tier: 4
# features: yield_from
# expect: stdout
def child():
    yield 1
    raise StopIteration(5)
def parent():
    yield from child()
x = parent()
print(next(x))
try: next(x)
except Exception as e: print(type(e).__name__, type(e.__cause__).__name__)
