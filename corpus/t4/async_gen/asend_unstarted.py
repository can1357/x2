# tier: 4
# features: async_gen, asend, athrow, aclose
# expect: stdout
def run(c):
    try:
        while True:
            print('suspend', c.send(None))
    except StopIteration as e:
        print('return', e.value)
async def g(): yield 1
x = g()
try: x.asend(2).send(None)
except Exception as e: print(type(e).__name__)
run(x.asend(None))
run(x.aclose())
