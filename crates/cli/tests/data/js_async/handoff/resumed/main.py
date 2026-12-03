# RUN: %tiers %s
# RUN: --jit=on --jit-hotloop=4 %s
# RUN: --jit-stress --jit-hotloop=3 %s
# RUN: --jit=on --gc-stress %s
# RUN: --jit=on --gc-stress --jit-hotloop=4 %s
# STDOUT-FILE: main.stdout

import asyncio, sys
import jsmod

# Python reaches the JS coroutines of a hot chain of jobs while their resumption jobs are
# queued (the awaited promise is fulfilled, no job ran yet) and closes one, throws into
# another and resumes a third by hand: the queued job must then find its coroutine
# finished, or suspended where the hand resumption left it, in every tier. A driver
# promise is also awaited from Python while a JS frame awaits it.
held = []
rows = set()
act = False

def cb(i, tag):
    held.append((i, sys._getframe(1).f_generator))
    return i

def hit(drivers):
    if not act:
        return
    for i, coro in held:
        kind = i % 8
        if kind == 3:
            coro.close()
            rows.add(("closed", coro.cr_frame is None, coro.cr_running))
        elif kind == 5:
            try:
                coro.throw(ValueError("thrown"))
            except ValueError as error:
                rows.add(("threw", str(error), coro.cr_frame is None))
        elif kind == 6:
            awaited = coro.send(7)
            rows.add(("sent", type(awaited).__name__, coro.cr_frame is None, type(coro.cr_await).__name__))
    watched.append(drivers[1])

watched = []

async def main():
    global act
    totals = set()
    for round in range(200):
        act = round % 3 == 2
        held.clear()
        watched.clear()
        out = await jsmod.burst(cb, hit, 24)
        totals.add((act, tuple(out)))
        if watched:
            rows.add(("watched", await watched[0]))
    for row in sorted(totals, key=repr):
        print(row)

asyncio.run(main())
for row in sorted(rows, key=repr):
    print(row)
