# tier: 6
# features: traceback, frames, tracing, cpython_suite
# expect: stdout
# After a frame object got `f_trace` (as pdb and bdb assign it), a later frame of another
# function at the same stack depth still gets its own frame object in tracebacks: code, line
# and instruction offset agree (test_doctest after its pdb doctests).
import sys


def victim():
    frame = sys._getframe()
    frame.f_trace = lambda *args: None
    return frame.f_code.co_name


def other():
    value = {"a": 1}
    return value["missing"]


def call(function):
    return function()


print(call(victim))
try:
    call(other)
except KeyError as error:
    tb = error.__traceback__
    while tb is not None:
        code = tb.tb_frame.f_code
        valid = tb.tb_lasti // 2 < len(list(code.co_positions()))
        print(code.co_name, tb.tb_lineno, valid, tb.tb_frame.f_lineno == tb.tb_lineno)
        tb = tb.tb_next
