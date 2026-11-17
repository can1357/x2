# tier: 4
# features: async_gen, settrace, monitoring, async_for
# expect: stdout
import sys
events = []
def tracer(frame, event, arg):
    if frame.f_code.co_name in ('agen', 'main'):
        events.append((frame.f_code.co_name, event, frame.f_lineno - BASE))
    return tracer
def run(c):
    try:
        while True:
            c.send(None)
    except StopIteration as e:
        return e.value
BASE = 0
async def agen():
    yield 1
    raise ValueError
async def agen2():
    yield 1
    yield 2
async def main2():
    return [v async for v in agen2()]
async def main():
    out = []
    try:
        async for v in agen():
            out.append(v)
    except ValueError:
        out.append('err')
    return out
BASE = agen.__code__.co_firstlineno
sys.settrace(tracer)
r = run(main())
sys.settrace(None)
print(r)
for e in events:
    print(e)
mon = sys.monitoring
E = mon.events
names = {}
def make(name):
    def cb(code, *args):
        if code.co_name in ('agen2', 'main2'):
            names.setdefault('log', []).append((name, code.co_name))
    return cb
mon.use_tool_id(3, 'probe')
for name in ['PY_START', 'PY_RESUME', 'PY_YIELD', 'PY_RETURN', 'RAISE', 'STOP_ITERATION', 'PY_UNWIND', 'RERAISE', 'EXCEPTION_HANDLED']:
    mon.register_callback(3, getattr(E, name), make(name))
mon.set_events(3, E.PY_START | E.PY_RESUME | E.PY_YIELD | E.PY_RETURN | E.RAISE | E.STOP_ITERATION | E.PY_UNWIND | E.RERAISE | E.EXCEPTION_HANDLED)
print(run(main2()))
mon.set_events(3, 0)
mon.free_tool_id(3)
for entry in names['log']:
    print(entry)
