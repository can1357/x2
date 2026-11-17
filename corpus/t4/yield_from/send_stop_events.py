# tier: 4
# features: yield_from, monitoring, settrace
# expect: stdout
import sys
mon = sys.monitoring
E = mon.events
log = []
mon.use_tool_id(3, 'probe')
mon.register_callback(3, E.STOP_ITERATION, lambda code, off, exc: log.append(('STOP', code.co_name, repr(exc))))
mon.register_callback(3, E.RAISE, lambda code, off, exc: log.append(('RAISE', code.co_name, type(exc).__name__)))
mon.set_events(3, E.STOP_ITERATION | E.RAISE)
def inner():
    yield 4
    return 5
def g():
    r = yield from [1, 2]
    r2 = yield from iter((3,))
    r3 = yield from inner()
    return (r, r2, r3)
def drive(it):
    try:
        while True:
            print('item', next(it))
    except StopIteration as e:
        return e.value
print(drive(g()))
mon.set_events(3, 0)
mon.free_tool_id(3)
for entry in log:
    print(entry)
events = []
def tracer(frame, event, arg):
    if frame.f_code.co_name == 'g':
        events.append((event, type(arg).__name__ if event == 'exception' else None))
    return tracer
sys.settrace(tracer)
drive(g())
sys.settrace(None)
print(events)
