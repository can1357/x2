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
    try: yield 1
    finally: print('cleanup')
x = g()
run(x.__anext__())
run(x.aclose())
run(x.aclose())
