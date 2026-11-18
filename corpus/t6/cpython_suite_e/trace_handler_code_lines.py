# tier: 6
# features: tracing, frames, cpython_suite
# expect: stdout
# Handler entries and cleanups the compiler generates start no line (test_sys_settrace).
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

def named():
    try:
        try:
            raise Exception
        except Exception as e:
            raise
            x = "dead"
    except Exception:
        pass

def tight():
    items = range(0, 3)
    try:
        i = 0
        while 1:
            b = items[i]; i += 1
    except IndexError:
        pass

def star():
    try:
        raise ExceptionGroup("eg", [ValueError(1)])
    except* ValueError as e:
        "caught"
    return 1

for func in (named, tight, star):
    trace(func)
