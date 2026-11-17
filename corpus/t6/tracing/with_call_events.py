# tier: 6
# features: monitoring, settrace
# expect: stdout
# `with` reports CALL for __enter__ and, on the normal exit path only, __exit__; native ones get C_RETURN.
import io
import sys

E = sys.monitoring.events
seen = []

def name(callable_):
    return getattr(callable_, "__qualname__", type(callable_).__name__)

sys.monitoring.use_tool_id(3, "with-calls")
sys.monitoring.register_callback(3, E.CALL, lambda code, off, c, arg: seen.append(("call", name(c))))
sys.monitoring.register_callback(3, E.C_RETURN, lambda code, off, c, arg: seen.append(("ret", name(c))))
sys.monitoring.register_callback(3, E.C_RAISE, lambda code, off, c, arg: seen.append(("raise", name(c))))

class Manager:
    def __enter__(self):
        return self
    def __exit__(self, *exc):
        return False

class Failing(Manager):
    def __enter__(self):
        raise KeyError("enter")

sys.monitoring.set_events(3, E.CALL | E.C_RETURN | E.C_RAISE)
buffer = io.StringIO()
with buffer:
    pass
with Manager():
    pass
try:
    with io.StringIO():
        1 / 0
except ZeroDivisionError:
    pass
try:
    with Failing():
        pass
except KeyError:
    pass
sys.monitoring.set_events(3, 0)
sys.monitoring.free_tool_id(3)
for event in seen:
    print(*event)

profiled = []
def profiler(frame, event, arg):
    if event.startswith("c_"):
        profiled.append((event, name(arg)))
sys.setprofile(profiler)
with io.BytesIO():
    pass
sys.setprofile(None)
print(profiled)
