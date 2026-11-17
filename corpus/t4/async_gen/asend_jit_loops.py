# tier: 4
# features: async_gen, async_for, jit
# expect: stdout
class Pause:
    def __await__(self):
        return (yield 'pause')
def run(c):
    pauses = 0
    try:
        while True:
            c.send(None)
            pauses += 1
    except StopIteration as e:
        return e.value, pauses
async def numbers(n, pause_at=-1, fail_at=-1):
    for i in range(n):
        if i == pause_at:
            await Pause()
        if i == fail_at:
            raise KeyError(i)
        yield i if i % 500 else i * 0.5
async def total(n, **kw):
    s = 0
    try:
        async for v in numbers(n, **kw):
            s += v
    except KeyError as e:
        return 'failed', e.args[0], s
    return s
async def early(n):
    ag = numbers(n)
    async for v in ag:
        if v == n - 3:
            break
    rest = [v async for v in ag]
    return v, rest
async def nested(n):
    out = 0
    for k in range(3):
        out += sum([v * k async for v in numbers(n)])
    return out
print(run(total(3000)))
print(run(total(3000, pause_at=2500)))
print(run(total(3000, fail_at=2999)))
print(run(early(2000)))
print(run(nested(1500)))
