# tier: 4
# features: coroutines, await
# expect: stdout
def run(c):
    try:
        while True:
            print('suspend', c.send(None))
    except StopIteration as e:
        print('return', e.value)
async def f():
    try: await 1
    except Exception as e: print(type(e).__name__)
run(f())
