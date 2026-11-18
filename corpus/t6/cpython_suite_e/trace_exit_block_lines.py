# tier: 6
# features: tracing, frames, cpython_suite
# expect: stdout
# The return after a `with` or `try` block takes the line before it, a class body end the
# line its path came from (test_sys_settrace).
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

def in_with():
    with Ctx():
        if False:
            pass

def in_try():
    try:
        if False:
            pass
    except Exception:
        X

def class_body(flag):
    class C:
        if flag:
            a = 1
        else:
            a = 2
    return C

trace(in_with)
trace(in_try)
base = class_body.__code__.co_firstlineno
def tracer(frame, event, arg):
    if frame.f_code.co_name == "C":
        print(event, frame.f_lineno - base)
    return tracer
for flag in (True, False):
    sys.settrace(tracer)
    class_body(flag)
    sys.settrace(None)
