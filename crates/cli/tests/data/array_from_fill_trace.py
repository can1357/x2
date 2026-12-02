"""Helpers for array_from_fill_trace.mjs: a tracing function, and a dict key equal to an index."""

import sys


def traced_calls(run, name):
    """`run()` under a tracing function: its result and the calls of functions named `name`."""
    calls = 0

    def tracer(frame, event, arg):
        nonlocal calls
        if event == "call" and frame.f_code.co_name == name:
            calls += 1

    sys.settrace(tracer)
    try:
        result = run()
    finally:
        sys.settrace(None)
    return [result, calls]


# `True == 1`: `Get(bool_keyed, 1)` finds "one".
bool_keyed = {True: "one", "length": 3}
