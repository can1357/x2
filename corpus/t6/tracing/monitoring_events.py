# tier: 6
# features: sys, monitoring
# expect: stdout
import sys
mon = sys.monitoring
TOOL = 3
mon.use_tool_id(TOOL, "test")
seen = []
def on_start(code, offset):
    if code.co_name == "target":
        seen.append(("PY_START", code.co_name))
def on_return(code, offset, value):
    if code.co_name == "target":
        seen.append(("PY_RETURN", code.co_name, value))
mon.register_callback(TOOL, mon.events.PY_START, on_start)
mon.register_callback(TOOL, mon.events.PY_RETURN, on_return)
mon.set_events(TOOL, mon.events.PY_START | mon.events.PY_RETURN)
def target(x):
    return x + 1
target(1)
target(5)
mon.set_events(TOOL, 0)
target(9)
mon.free_tool_id(TOOL)
print(seen)
print(mon.get_tool(TOOL))
