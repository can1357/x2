# tier: 4
# features: coroutines, await
# expect: stdout
def run(c):
    try:
        while True:
            print('suspend', c.send(None))
    except StopIteration as e:
        print('return', e.value)
async def f(): raise StopIteration('x')
try: f().send(None)
except Exception as e: print(type(e).__name__, type(e.__cause__).__name__)
