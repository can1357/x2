# tier: 4
# features: async_with, await
# expect: stdout
def run(c):
    try:
        while True:
            print('suspend', c.send(None))
    except StopIteration as e:
        print('return', e.value)
class C:
    def __init__(self, name, suppress=False):
        self.name, self.suppress = name, suppress
    async def __aenter__(self):
        print('enter', self.name)
        return self.name
    async def __aexit__(self, t, v, tb):
        print('exit', self.name, t.__name__ if t else None)
        return self.suppress
async def f():
    try:
        async with C('a'): raise KeyError('x')
    except Exception as e: print(type(e).__name__)
run(f())
