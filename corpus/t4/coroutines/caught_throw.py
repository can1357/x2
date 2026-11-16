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
    except ValueError: return 'caught'
c = f()
print(c.send(None))
try: c.throw(ValueError('x'))
except StopIteration as e: print(e.value)
