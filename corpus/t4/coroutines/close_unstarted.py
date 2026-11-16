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
    try: print('body')
    finally: print('finally')
c = f()
print(c.close())
try: c.send(None)
except Exception as e: print(type(e).__name__)
