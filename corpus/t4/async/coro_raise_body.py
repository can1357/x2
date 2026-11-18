# tier: 4
# features: coroutines, exceptions, jit
# expect: stdout
# Helpers raising inside inlined coroutine bodies themselves (ADR 0117 slice 3), driven by a
# tiny send loop: an awaited coroutine whose list.pop raises, caught by the awaiting loop or
# escaping it to the driver, and a body that catches its own error; state afterwards.
class Step:
    def __await__(self):
        yield None
async def top(stack):
    if len(stack) == 6:
        await Step()
    return stack.pop() * 2
async def awaits_top(n):
    t = 0
    for i in range(n):
        try:
            t += await top(list(range(i % 7)))
        except IndexError:
            t -= 1
    return t
async def awaits_top_escapes(n):
    t = 0
    stack = list(range(n // 3))
    for i in range(n):
        t += await top(stack)
    return t
async def popping(stack, n):
    t = 0
    for i in range(n):
        try:
            t += stack.pop()
        except IndexError:
            t -= 1
        if i % 3 == 0:
            await Step()
    return t
async def pop_caller(n):
    try:
        return await awaits_top_escapes(n)
    except IndexError as e:
        return ('caught', str(e))
def run(coro):
    steps = 0
    while True:
        try:
            coro.send(None)
            steps += 1
        except StopIteration as e:
            return steps, e.value
        except IndexError as e:
            return steps, 'escaped', e.args, coro.cr_frame is None
for n in (5, 60, 300, 1000):
    print(n, run(awaits_top(3 * n)), run(awaits_top_escapes(n)))
for n in (5, 60, 300, 1000):
    print(n, run(popping(list(range(n // 2)), n)), run(pop_caller(n)))
