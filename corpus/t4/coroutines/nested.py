# tier: 4
# features: coroutines, await
# expect: stdout
def run(c):
    try:
        while True:
            print('suspend', c.send(None))
    except StopIteration as e:
        print('return', e.value)
async def a(): return 7
async def b(): return (await a()) + 2
run(b())
