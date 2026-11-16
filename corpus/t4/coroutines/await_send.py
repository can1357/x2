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
    return await A()
c = f()
print(c.send(None))
try: c.send(42)
except StopIteration as e: print(e.value)
