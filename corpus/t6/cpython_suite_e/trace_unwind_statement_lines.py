# tier: 6
# features: tracing, frames, cpython_suite
# expect: stdout
# `break`, `continue` and `return` report their line before a `finally` body or `__exit__`
# runs (test_sys_settrace).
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

class Ctx:
    def __enter__(self):
        return self
    def __exit__(self, *args):
        return False

def through_finally():
    for i in range(3):
        try:
            if i > 0:
                break
            continue
        finally:
            i = 10

def returns():
    try:
        return 2
    finally:
        4

def with_exit():
    for i in (1, 2):
        with Ctx():
            break
    pass

for func in (through_finally, returns, with_exit):
    trace(func)
