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
async def b():
    c = a()
    print(await c)
    try: await c
    except Exception as e: print(type(e).__name__)
run(b())
