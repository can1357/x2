# tier: 4
# features: generators, caught
# expect: stdout
def g():
    try: yield 'ready'
    except ValueError as e: yield type(e).__name__
    yield 'after'
x = g()
print(next(x))
print(x.throw(ValueError('x')))
print(next(x))
x.close()
