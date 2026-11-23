import sys

sys.path.insert(0, sys.argv[1])
import t_monitoring as m

mon = sys.monitoring
E = mon.events
NAMES = {getattr(E, name): name for name in dir(E) if name.isupper() and name != "NO_EVENTS"}
INDEX = {name: bit.bit_length() - 1 for bit, name in NAMES.items()}


class CodeLike:
    """What C code passes as the code object (numba passes a dispatcher's code-like object)."""

    def __repr__(self):
        return "<codelike>"


CODE = CodeLike()
log = []
# (tool, event name) -> what the callback does next instead of returning None
plan = {}


def describe(value):
    if isinstance(value, BaseException):
        return f"{type(value).__name__}{value.args!r}"
    return value


def callback(tool, name):
    def hook(*args):
        if args[0] is not CODE:
            # Python-level events of this script: not under test.
            return None
        log.append((tool, name, tuple(describe(a) for a in args[1:])))
        action = plan.pop((tool, name), None)
        if action == "disable":
            return mon.DISABLE
        if action == "raise":
            raise RuntimeError(f"callback {tool} {name} failed")
        return None

    return hook


def show(label, thunk):
    log.clear()
    try:
        result = thunk()
    except Exception as error:
        print(label, "!!", type(error).__name__, error, log)
        return
    if isinstance(result, tuple) and len(result) == 3 and isinstance(result[0], int):
        status, active, pending = result
        result = (status, active, describe(pending))
    print(label, "->", result, log)


def actives():
    return {NAMES[1 << i]: mask for i, mask in enumerate(m.enter()) if mask}


def fire(name, *args, **kw):
    return m.fire(INDEX[name], CODE, *args, **kw)


A, B = 3, 4
mon.use_tool_id(A, "tool a")
mon.use_tool_id(B, "tool b")
for tool in (A, B):
    for bit, name in NAMES.items():
        if name != "BRANCH":
            mon.register_callback(tool, bit, callback(tool, name))

show("no events", actives)
mon.set_events(A, E.PY_START | E.PY_RETURN | E.RAISE | E.LINE | E.CALL | E.STOP_ITERATION
               | E.PY_UNWIND | E.JUMP | E.BRANCH)
mon.set_events(B, E.PY_START | E.RAISE | E.PY_RESUME | E.PY_YIELD | E.PY_THROW | E.RERAISE
               | E.EXCEPTION_HANDLED)
show("after set_events", actives)
show("inactive state", lambda: fire("C_RETURN", 4, 1))

show("PY_START", lambda: fire("PY_START", 10))
show("PY_RESUME", lambda: fire("PY_RESUME", 12))
show("PY_RETURN", lambda: fire("PY_RETURN", 14, 42))
show("PY_YIELD", lambda: fire("PY_YIELD", 16, "y"))
show("CALL", lambda: fire("CALL", 18, len, "x"))
show("LINE", lambda: fire("LINE", 20, 7))
show("JUMP", lambda: fire("JUMP", 22, 40))
show("BRANCH_LEFT", lambda: fire("BRANCH_LEFT", 24, 26))
show("BRANCH_RIGHT", lambda: fire("BRANCH_RIGHT", 24, 60))
m.set_active(INDEX["BRANCH"], m.enter()[INDEX["BRANCH_RIGHT"]])
show("BRANCH (deprecated)", lambda: fire("BRANCH", 24, 62))
show("STOP_ITERATION", lambda: fire("STOP_ITERATION", 28, 5))
show("STOP_ITERATION tuple", lambda: fire("STOP_ITERATION", 28, (1, 2)))

boom = ValueError("boom")
show("RAISE", lambda: fire("RAISE", 30, exc=boom))
show("RAISE keeps the exception", lambda: fire("RAISE", 30, exc=boom)[2] is boom)
show("RAISE without exception", lambda: fire("RAISE", 30))
show("PY_UNWIND", lambda: fire("PY_UNWIND", 32, exc=KeyError("k")))
show("PY_THROW", lambda: fire("PY_THROW", 34, exc=GeneratorExit()))
show("RERAISE", lambda: fire("RERAISE", 36, exc=TypeError("t")))
show("EXCEPTION_HANDLED", lambda: fire("EXCEPTION_HANDLED", 38, exc=OSError(2, "x")))
show("negative offset", lambda: fire("PY_START", -2))
show("negative offset with exception", lambda: fire("RAISE", -2, exc=boom))

m.set_active(INDEX["C_RETURN"], (1 << A) | (1 << B))
m.set_active(INDEX["C_RAISE"], 1 << A)
show("C_RETURN", lambda: fire("C_RETURN", 40, 3.5))
show("C_RAISE", lambda: fire("C_RAISE", 40, exc=IndexError()))

# DISABLE of an instrumented event drops the tool from that state only.
plan[(A, "PY_START")] = "disable"
show("PY_START, A disables", lambda: fire("PY_START", 10))
show("PY_START again", lambda: fire("PY_START", 10))
show("same version keeps it off", actives)
mon.restart_events()
show("after restart_events", actives)
show("PY_START restored", lambda: fire("PY_START", 10))

# DISABLE of an other event unregisters the callback and fails.
plan[(B, "RAISE")] = "disable"
show("RAISE, B disables", lambda: fire("RAISE", 30, exc=boom))
show("B's RAISE callback removed", lambda: mon.register_callback(B, E.RAISE, None) is None)
show("RAISE after removal", lambda: fire("RAISE", 30, exc=boom))
plan[(A, "C_RAISE")] = "disable"
show("C_RAISE, A disables", lambda: fire("C_RAISE", 40, exc=IndexError()))

# A failing callback stops delivery.
plan[(B, "PY_START")] = "raise"
show("PY_START, B raises", lambda: fire("PY_START", 10))
plan[(A, "PY_RETURN")] = "raise"
show("PY_RETURN, A raises", lambda: fire("PY_RETURN", 14, None))

# A tool without a callback for the event is skipped.
mon.register_callback(A, E.LINE, None)
show("LINE without A's callback", lambda: fire("LINE", 20, 8))

# Changing the global events moves the version.
mon.set_events(B, E.PY_START)
show("B narrowed", actives)
mon.set_events(A, 0)
show("A off", actives)
show("PY_START with B only", lambda: fire("PY_START", 10))
mon.clear_tool_id(B)
show("B cleared", actives)
show("PY_START after clear", lambda: fire("PY_START", 10))
mon.free_tool_id(A)
mon.free_tool_id(B)
show("freed", actives)
