# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off %s
# RUN: --jit=on --baseline=on %s
# ENV: X2_JIT_IR_PICOS=1000000
# STDERR: empty.out
# STDOUT: sunk_awaitable.py.out

# Trace exits materialize the sunk async_generator_asend once, without warning about an unawaited coroutine.

import sys

async def generate():
    i = 2
    while True:
        yield i
        i += 1

async def sift(ch, prime):
    async for i in ch:
        if i % prime != 0:
            yield i

async def primes(n):
    ch = generate()
    total = 0
    for _ in range(n):
        prime = await ch.__anext__()
        total += prime
        ch = sift(ch, prime)
    return total

def run(n):
    try:
        primes(n).send(None)
    except StopIteration as stop:
        return stop.value

sys.setrecursionlimit(5000)
print(run(300), run(500))
