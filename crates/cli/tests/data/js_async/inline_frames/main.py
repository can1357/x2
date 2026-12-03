# RUN: %tiers %s
# RUN: --jit=on --jit-hotloop=4 %s
# STDOUT: 26745840
# STDOUT: ('#leaf', 'coroutine', True, True, True, True, 'coroutine', True)
# STDOUT: ('pub', 'coroutine', True, True, True, True, None, None)
# STDOUT: [(False, None), (False, None), (False, None), (False, None)]

import asyncio, sys
import jsmod

probe = False
seen = set()
objects = []

def cb(x):
    if probe:
        # The JS async body that called us, and its caller's: frames a trace runs inline
        # until this path leaves it.
        frame = sys._getframe(1)
        coro = frame.f_generator
        outer = frame.f_back.f_generator
        seen.add((
            frame.f_code.co_name,
            type(coro).__name__,
            coro.cr_running,
            coro.cr_frame is frame,
            coro is sys._getframe(1).f_generator,
            outer is not coro,
            type(outer).__name__ if outer is not None else None,
            outer.cr_running if outer is not None else None,
        ))
        if len(objects) < 4:
            objects.append(coro)
    return x

async def main():
    global probe
    total = 0
    for round in range(90):
        probe = round >= 60 and round % 3 == 0
        values = await jsmod.burst(cb, 24)
        total += sum(v if isinstance(v, (int, float)) else sum(v) for v in values)
    return total

print(asyncio.run(main()))
for row in sorted(seen, key=repr):
    print(row)
# Once their bodies finished the coroutines are closed and keep no frame.
print([(c.cr_running, c.cr_frame) for c in objects])
