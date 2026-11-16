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
    value = yield 'ready'
    yield value
x = g()
run(x.asend(None))
run(x.asend(2**80))
run(x.aclose())
