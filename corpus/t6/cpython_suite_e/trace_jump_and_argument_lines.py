# tier: 6
# features: tracing, frames, cpython_suite
# expect: stdout
# A call argument on a line of its own is loaded at that line, so line events step through
# it and back to the call; `frame.f_lineno = n` in a trace function reads back `n` at once
# (test_pdb gh-94215).
import sys


def func():
    def inner(v):
        pass

    inner(
        42
    )
    return inner(
        "x",
    )


def run(jumps):
    events = []
    budget = [jumps]

    def tracer(frame, event, arg):
        if frame.f_code is func.__code__:
            events.append((event, frame.f_lineno - func.__code__.co_firstlineno))
            if event == "line" and frame.f_lineno == func.__code__.co_firstlineno + 4:
                if budget[0]:
                    budget[0] -= 1
                    frame.f_lineno = func.__code__.co_firstlineno + 1
                    events.append(("jumped", frame.f_lineno - func.__code__.co_firstlineno))
        return tracer

    sys.settrace(tracer)
    try:
        func()
    finally:
        sys.settrace(None)
    print(jumps, events)


for jumps in (0, 1, 2):
    run(jumps)
