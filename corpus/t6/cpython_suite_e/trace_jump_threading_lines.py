# tier: 6
# features: tracing, frames, cpython_suite
# expect: stdout
# A jump is threaded or a branch inverted only over a jump on the same line: `break` keeps its
# line (test_sys_settrace); an async for back edge has none.
import sys

def trace(func, *args):
    base = func.__code__.co_firstlineno
    events = []
    def tracer(frame, event, arg):
        if frame.f_code is func.__code__:
            line = frame.f_lineno
            events.append((event, None if line is None else line - base))
        return tracer
    sys.settrace(tracer)
    try:
        func(*args)
    except Exception as exc:
        events.append(type(exc).__name__)
    sys.settrace(None)
    print(func.__name__, events)

def if_break():
    seq = [1, 0]
    while seq:
        n = seq.pop()
        if n:
            break
    else:
        n = 99
    return n

async def arange(n):
    for i in range(n):
        yield i

async def async_for():
    async for i in arange(2):
        if i > 100:
            break

def run_async():
    try:
        async_for().send(None)
    except StopIteration:
        pass

trace(if_break)
base = async_for.__code__.co_firstlineno
def tracer(frame, event, arg):
    if frame.f_code is async_for.__code__ and event == "line":
        print(frame.f_lineno - base)
    return tracer
sys.settrace(tracer)
run_async()
sys.settrace(None)
