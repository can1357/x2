# tier: 4
# features: coroutines, await
# expect: stdout
def run(c):
    try:
        while True:
            print('suspend', c.send(None))
    except StopIteration as e:
        print('return', e.value)
class A:
    def __await__(self): return []
async def f():
    try: await A()
    except Exception as e: print(type(e).__name__)
run(f())
