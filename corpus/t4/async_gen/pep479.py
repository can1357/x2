# tier: 4
# features: async_gen, asend, athrow, aclose
# expect: stdout
def run(c):
    try:
        while True:
            print('suspend', c.send(None))
    except StopIteration as e:
        print('return', e.value)
async def g():
    yield 1
    raise StopAsyncIteration('x')
x = g()
run(x.__anext__())
try: x.__anext__().send(None)
except Exception as e: print(type(e).__name__, type(e.__cause__).__name__)
