# tier: 6
# features: tracing, monitoring, generators, cpython_suite
# expect: stdout
# A for loop exhausting a generator that returned a value reports STOP_ITERATION with
# StopIteration(value), which the legacy tracer sees as an 'exception' event; a generator
# returning None ends the loop without an event (test_pdb next_command_in_generator_*).
import sys


def gen(value):
    yield 0
    return value


def caller(value):
    for x in gen(value):
        pass

    def sub():
        result = yield from gen(value)
        return result

    for x in sub():
        pass


def tracer(frame, event, arg):
    if event == "exception":
        line = frame.f_lineno - caller.__code__.co_firstlineno
        print(" ", frame.f_code.co_name, event, line, arg[0].__name__, arg[1].args)
    return tracer


for value in (1, None):
    print("settrace", value)
    sys.settrace(tracer)
    caller(value)
    sys.settrace(None)
events = sys.monitoring.events
sys.monitoring.use_tool_id(3, "test")
sys.monitoring.register_callback(
    3, events.STOP_ITERATION,
    lambda code, offset, exception: print("  STOP", code.co_name, exception.args))
sys.monitoring.set_events(3, events.STOP_ITERATION)
for value in (2, None):
    print("monitoring", value)
    caller(value)
sys.monitoring.set_events(3, 0)
sys.monitoring.free_tool_id(3)
