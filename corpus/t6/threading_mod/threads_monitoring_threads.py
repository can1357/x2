# tier: 6
# features: py315, threading, trace
# expect: stdout
# sys.monitoring tools are interpreter-wide: events set on one thread fire on a thread that is
# already running (waiting with the GIL released), and stop on every thread when cleared.
import sys, threading

def g(): return 1
def h(): return 2

ready = threading.Event(); go = threading.Event(); done = threading.Event()
def worker():
    ready.set(); go.wait()
    h()
    done.set()

m = sys.monitoring; E = m.events
m.use_tool_id(4, "iso"); starts = []
m.register_callback(4, E.PY_START, lambda code, off: starts.append((threading.current_thread().name, code.co_name)))
t = threading.Thread(target=worker, name="M"); t.start(); ready.wait()
m.set_events(4, E.PY_START)
go.set(); done.wait()
m.set_events(4, 0)
t.join()
g()
m.free_tool_id(4)
print(sorted(set(c for c in starts if c[1] in ('g', 'h'))))
