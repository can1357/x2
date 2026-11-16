# tier: 4
# features: generators, pep479
# expect: stdout
def g():
    yield next(iter(()))
x = g()
try: next(x)
except Exception as e: print(type(e).__name__, type(e.__cause__).__name__)
