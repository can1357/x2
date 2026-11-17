# tier: 5
# features: match, settrace, cpython_suite
# expect: stdout
# Line events of a match statement (test_patma.TestTracing): the subject's line even for a
# local, each tested case's line (also `case _:`), captures stored on the case line, and no
# line of its own for the jump out of a case or the implicit return.
import sys

def trace_lines(func, *args):
    lines = []
    def tracer(frame, event, arg):
        if event == 'line' and frame.f_code is func.__code__:
            lines.append(frame.f_lineno - func.__code__.co_firstlineno)
        return tracer
    sys.settrace(tracer)
    try:
        func(*args)
    finally:
        sys.settrace(None)
    return lines

def commands(command):
    match command.split():
        case ["go", direction] if direction in "nesw":
            return f"go {direction}"
        case ["go", _]:
            return "no go"
        case x:
            return x

def constant(command):
    match command:
        case 1:
            if False:
                return 1
        case _:
            if False:
                return 0

def ladder(x):
    if x:
        y = 1
    else:
        y = 2

def tail(x):
    if x:
        y = 1
for args in (("go n",), ("go x",), ("spam",)):
    print(trace_lines(commands, *args))
print(trace_lines(constant, 1), trace_lines(constant, 0))
print(trace_lines(ladder, 1), trace_lines(ladder, 0), trace_lines(tail, 0), trace_lines(tail, 1))

import collections.abc
class Parent:
    pass
collections.abc.Sequence.register(Parent)
match Parent():
    case [*_]:
        print("sequence without __len__")
