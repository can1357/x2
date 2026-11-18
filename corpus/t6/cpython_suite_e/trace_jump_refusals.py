# tier: 6
# features: tracing, frames, cpython_suite
# expect: stdout
# `frame.f_lineno = n` may not enter a `for` body, an `except` block or a `with` body, nor
# jump from a 'call' event; a jump from a yield's event abandons the yield
# (test_sys_settrace JumpTestCase).
import sys

def jump(func, source, target, event="line"):
    output = []
    base = func.__code__.co_firstlineno
    done = []
    def tracer(frame, ev, arg):
        if not done and ev == event and frame.f_lineno == base + source:
            done.append(True)
            try:
                frame.f_lineno = base + target
            except ValueError as exc:
                output.append(str(exc))
        return tracer
    sys.settrace(tracer)
    func(output)
    sys.settrace(None)
    print(func.__name__, output)

def into_for(output):
    output.append(1)
    for i in range(1):
        output.append(3)

def into_except(output):
    try:
        output.append(2)
    except ValueError:
        output.append(4)

def into_with(output):
    output.append(1)
    with open(__file__) as f:
        output.append(3)

def from_yield(output):
    def gen():
        output.append(2)
        yield 3
    next(gen())
    output.append(5)

def from_call(output):
    def nested():
        output.append(2)
    nested()

jump(into_for, 1, 3)
jump(into_except, 2, 4)
jump(into_with, 1, 3)
jump(from_yield, 3, 2, "return")
jump(from_call, 1, 2, "call")
