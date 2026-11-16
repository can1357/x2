# tier: 4
# features: generators, exhausted
# expect: stdout
def g():
    yield 1
x = g()
print(list(x))
try: x.throw(ValueError('x'))
except Exception as e: print(type(e).__name__)
print(next(x, 'done'))
