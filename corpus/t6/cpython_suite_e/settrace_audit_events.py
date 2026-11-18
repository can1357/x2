# tier: 6
# features: sys, audit, tracing, cpython_suite
# expect: stdout
# sys.settrace and sys.setprofile (and the all-threads variants) raise the
# `sys.settrace`/`sys.setprofile` audit events before installing anything; a hook that
# raises stops the installation (test_audit).
import sys
import threading

events = []


def hook(event, args):
    if event.startswith("sys.set"):
        events.append((event, args))
        if blocked:
            raise RuntimeError("blocked " + event)


blocked = False
sys.addaudithook(hook)
sys.settrace(None)
sys.setprofile(None)
threading.settrace_all_threads(None)
threading.setprofile_all_threads(None)
print(events)
blocked = True
try:
    sys.settrace(lambda *args: None)
except RuntimeError as error:
    print(error, sys.gettrace())
try:
    sys.setprofile(lambda *args: None)
except RuntimeError as error:
    print(error, sys.getprofile())
blocked = False
