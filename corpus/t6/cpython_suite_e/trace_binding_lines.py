# tier: 6
# features: tracing, frames, cpython_suite
# expect: stdout
# A decorated definition binds on its `class`/`def` line, and a bare name statement has a
# line (test_sys_settrace).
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

def decorator(arg):
    return lambda c: c

def decorated():
    @decorator(1)
    @decorator(
        2,
    )
    class D:
        pass
    @decorator(3)
    def g():
        pass

def bare_name(self):
    self
    return self

trace(decorated)
trace(bare_name, 0)
