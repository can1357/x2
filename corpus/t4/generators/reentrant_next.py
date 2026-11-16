# tier: 4
# features: generators, reentrant
# expect: stdout
def g():
    try: next(x)
    except Exception as e: print(type(e).__name__)
    yield 'alive'
x = g()
print(next(x))
x.close()
