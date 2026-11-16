# tier: 4
# features: async_iter, async_for
# expect: stdout
def run(c):
    try:
        while True:
            print('suspend', c.send(None))
    except StopIteration as e:
        print('return', e.value)
class I:
    def __init__(self): self.n = 0
    def __aiter__(self):
        print('aiter')
        return self
    async def __anext__(self):
        self.n += 1
        if self.n > 3: raise StopAsyncIteration
        return self.n
class Bad:
    def __aiter__(self): return self
    async def __anext__(self): raise ValueError('x')
async def f():
    try:
        async for n in Bad(): print(n)
        else: print('else')
    except Exception as e: print(type(e).__name__)
run(f())
