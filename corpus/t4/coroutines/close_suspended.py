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
    def __await__(self):
        value = yield 'pause'
        return value
async def f():
    try: await A()
    finally: print('finally')
c = f()
print(c.send(None))
print(c.close())
try: c.send(None)
except Exception as e: print(type(e).__name__)
