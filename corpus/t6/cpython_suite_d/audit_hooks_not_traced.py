# tier: 6
# features: sys, tracing, cpython_suite
# expect: stdout
# sys.audit runs audit hooks with tracing and profiling off unless the hook has a true
# __cantrace__ attribute (CPython's sys_audit_tstate; pdb no longer stops inside regrtest's
# audit hook, test_pdb).
import sys

seen = []


def hook(event, args):
    if event.startswith("t."):
        seen.append(("hook", event))


def traced_hook(event, args):
    if event.startswith("t."):
        seen.append(("traced_hook", event))


traced_hook.__cantrace__ = True
sys.addaudithook(hook)
sys.addaudithook(traced_hook)


def tracer(frame, event, arg):
    if event == "call":
        seen.append(("call", frame.f_code.co_name))
    return None


def profiler(frame, event, arg):
    if event in ("call", "c_call"):
        seen.append(("profile", event, getattr(arg, "__name__", frame.f_code.co_name)))


def work():
    sys.audit("t.one", 1)
    snapshot[:] = seen


snapshot = []


sys.settrace(tracer)
work()
sys.settrace(None)
for entry in snapshot:
    print(entry)
seen.clear()
sys.setprofile(profiler)
work()
sys.setprofile(None)
for entry in snapshot:
    print(entry)
