# tier: 4
# features: generators, reentrant
# expect: stdout
def g():
    try: x.close()
    except Exception as e: print(type(e).__name__)
    yield 1
x = g()
print(next(x))
x.close()
