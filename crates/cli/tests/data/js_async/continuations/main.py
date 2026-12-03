# RUN: %tiers %s
# RUN: --jit=on --jit-hotloop=4 %s
# RUN: --jit-stress --jit-hotloop=3 %s
# STDOUT-FILE: main.stdout

import asyncio, sys
import jsmod

probe = False
seen = set()
objects = []
others = set()

def cb(x, tag):
    if probe:
        # The JS async frame a job resumed (a continuation trace runs it until this path
        # leaves it), or the callee that continuation runs inline.
        frame = sys._getframe(1)
        coro = frame.f_generator
        outer = frame.f_back.f_generator if frame.f_back is not None else None
        seen.add((
            tag,
            frame.f_code.co_name,
            type(coro).__name__,
            coro.cr_running,
            coro.cr_frame is frame,
            coro is sys._getframe(1).f_generator,
            tuple(sorted(name for name in frame.f_locals if name in ("got", "acc", "tail", "x"))),
            frame.f_back.f_code.co_name if frame.f_back is not None else None,
            (type(outer).__name__, outer.cr_running, outer is not coro) if outer is not None else None,
        ))
        # The coroutines of the other lanes, suspended at their awaits or finished.
        for other in objects:
            if other is not coro:
                held = other.cr_frame
                others.add((
                    other.cr_running,
                    held is None or held.f_code.co_name,
                    held is None or tuple(sorted(name for name in held.f_locals if name in ("got", "acc", "tail"))),
                ))
        if tag == "resumed" and len(objects) < 6:
            objects.append(coro)
    return x

async def main():
    global probe
    total = 0
    for round in range(120):
        probe = round >= 80 and round % 3 == 0
        del objects[:]
        values = await jsmod.burst(cb, 24)
        total += sum(values)
    return total

print(asyncio.run(main()))
for row in sorted(seen, key=repr):
    print(row)
for row in sorted(others, key=repr):
    print(row)
# Once their bodies finished the coroutines are closed and keep no frame.
print([(c.cr_running, c.cr_frame) for c in objects])
