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
    try:
        print('body')
        yield 1
    finally: print('cleanup')
x = g()
run(x.aclose())
try: x.__anext__().send(None)
except Exception as e: print(type(e).__name__)
