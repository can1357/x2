# RUN: %tiers %s
# RUN: --jit=on --jit-hotloop=4 %s
# RUN: --jit-stress --jit-hotloop=3 %s
# RUN: --jit=on --gc-stress %s
# RUN: --jit=on --gc-stress --jit-hotloop=4 %s
# STDOUT-FILE: main.stdout

import asyncio, gc, sys
import jsmod

# A Python callback, called from a job in the middle of a chain of jobs that hand over from
# compiled continuation to compiled continuation, looks at the JS coroutines around it:
# those whose job a continuation already ended (suspended at their second await, or
# finished) and those whose job has not run yet. State, frame, locals, awaited object and
# collector visibility must not depend on the tier that ended the job.
probe = False
held = []
rows = set()

def cb(x, tag):
    if tag == "start":
        if probe:
            held.append((x, sys._getframe(1).f_generator))
        return x
    if probe:
        me = sys._getframe(1).f_generator
        alive = {id(o) for o in gc.get_objects()}
        middle = len(held) // 2
        for index, (i, coro) in enumerate(held):
            frame = coro.cr_frame
            rows.add((
                tag,
                "before" if index < middle else "after",
                coro is me,
                coro.cr_running,
                frame is None or frame.f_code.co_name,
                frame is None or tuple(sorted((n, frame.f_locals[n]) for n in frame.f_locals if n in ("a", "b"))),
                frame is None or frame.f_locals.get("i") == i,
                type(coro.cr_await).__name__,
                id(coro) in alive,
            ))
    return x

async def main():
    global probe
    total = 0
    for round in range(160):
        probe = round >= 120 and round % 4 == 0
        held.clear()
        total += sum(await jsmod.burst(cb, 24))
    return total

print(asyncio.run(main()))
for row in sorted(rows, key=repr):
    print(row)
