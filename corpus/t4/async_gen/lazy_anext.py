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
    print('body')
    yield 1
x = g()
print('made')
op = x.__anext__()
print('operation made')
run(op)
run(x.aclose())
