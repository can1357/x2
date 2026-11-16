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
run(x.__anext__())
for _ in range(2):
    try: x.__anext__().send(None)
    except Exception as e: print(type(e).__name__)
run(x.aclose())
