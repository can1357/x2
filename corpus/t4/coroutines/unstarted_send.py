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
    print('body')
    return 3
c = f()
try: c.send(1)
except Exception as e: print(type(e).__name__)
run(c)
