"""Helpers for pure_callback_trace.mjs and jit_pure_window_tracing.mjs: tracing functions,
and a dict key equal to an index."""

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


_counted = [0]


def start_counting(name):
    """Sets a tracing function counting the calls of functions named `name` from now on."""
    _counted[0] = 0

    def tracer(frame, event, arg):
        if event == "call" and frame.f_code.co_name == name:
            _counted[0] += 1

    sys.settrace(tracer)


def stop_counting():
    """Unsets the tracing function [`start_counting`] set: the calls it counted."""
    sys.settrace(None)
    return _counted[0]


# `True == 1`: `Get(bool_keyed, 1)` finds "one".
bool_keyed = {True: "one", "length": 3}
