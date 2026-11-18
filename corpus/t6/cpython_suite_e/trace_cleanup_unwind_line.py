# tier: 6
# features: tracing, frames, cpython_suite
# expect: stdout
# An exception leaving through generated cleanup reports the line that raised in its 'return'
# event (CPython's RERAISE restores lasti); a bare except: has its line.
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

def leaves():
    try:
        raise KeyError
    except KeyError:
        raise ValueError

def bare():
    try:
        raise KeyError
    except:
        pass

async def anext_like():
    try:
        return next(iter(()))
    except StopIteration:
        raise StopAsyncIteration

def run():
    try:
        anext_like().send(None)
    except StopAsyncIteration:
        pass

trace(leaves)
trace(bare)
base = anext_like.__code__.co_firstlineno
def tracer(frame, event, arg):
    if frame.f_code is anext_like.__code__:
        print(event, frame.f_lineno - base)
    return tracer
sys.settrace(tracer)
run()
sys.settrace(None)
