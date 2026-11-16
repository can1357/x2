# tier: 4
# features: generators, send
# expect: stdout
def g():
    print('body')
    yield 1
x = g()
try: x.send(1)
except Exception as e: print(type(e).__name__)
print(next(x))
x.close()
