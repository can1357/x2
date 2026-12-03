# RUN: %tiers %s
# RUN: --jit=on --jit-hotloop=4 %s
# RUN: --jit-stress --jit-hotloop=3 %s
# RUN: --jit=on --gc-stress %s
# STDOUT-FILE: main.stdout

import asyncio, gc, sys
import jsmod

# A Python callback looks at JS coroutines that a job suspended at a pending promise
# (`outer` at its second await) or finished (`inner`), once those endings run from compiled
# continuations: state, frame, locals, awaited object and collector visibility.
probe = False
held = {}
rows = set()

def cb(x, tag):
    if probe:
        coro = sys._getframe(1).f_generator
        held.setdefault(tag, []).append(coro)
        if tag == "tail":
            alive = {id(o) for o in gc.get_objects()}
            for kind in ("inner", "outer"):
                for other in held.get(kind, ()):
                    if other is coro:
                        continue
                    frame = other.cr_frame
                    rows.add((
                        kind,
                        other.cr_running,
                        frame is None or frame.f_code.co_name,
                        frame is None or tuple(sorted(n for n in frame.f_locals if n in ("got", "acc", "tail", "x"))),
                        frame is None or frame.f_locals.get("got") == frame.f_locals.get("x", 0) * 2,
                        type(other.cr_await).__name__,
                        id(other) in alive,
                    ))
    return x

async def main():
    global probe
    total = 0
    for round in range(140):
        probe = round >= 100 and round % 4 == 0
        held.clear()
        total += sum(await jsmod.burst(cb, 12))
    return total

print(asyncio.run(main()))
for row in sorted(rows, key=repr):
    print(row)
