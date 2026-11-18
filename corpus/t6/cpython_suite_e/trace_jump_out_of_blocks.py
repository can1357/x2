# tier: 6
# features: tracing, frames, cpython_suite
# expect: stdout
# `frame.f_lineno = n` may leave `try`, `with`, `for` and `except` blocks (leaving an `except`
# block restores the exception it replaced); a jump to a `for` line restarts the loop
# (test_sys_settrace JumpTestCase).
import sys

def jump(func, source, target):
    output = []
    base = func.__code__.co_firstlineno
    done = []
    def tracer(frame, event, arg):
        if event == "line" and frame.f_lineno == base + source and not done:
            frame.f_lineno = base + target
            done.append(output.append("J"))
        return tracer
    sys.settrace(tracer)
    func(output)
    sys.settrace(None)
    print(func.__name__, output)

class Ctx:
    def __init__(self, output, value):
        self.output, self.value = output, value
    def __enter__(self):
        self.output.append(self.value)
    def __exit__(self, *exc_info):
        self.output.append(-self.value)

def out_of_try(output):
    try:
        output.append(2)
    except ValueError:
        output.append(4)
    output.append(5)

def out_of_with(output):
    with Ctx(output, 1):
        output.append(2)
    output.append(3)

def loop_line(output):
    for i in range(3):
        output.append(i)
    output.append(3)

def out_of_except(output):
    try:
        1 / 0
    except ZeroDivisionError:
        output.append(sys.exception() is not None)
    output.append(sys.exception() is None)

jump(out_of_try, 2, 5)
jump(out_of_with, 2, 3)
jump(loop_line, 2, 1)
jump(out_of_except, 4, 5)
