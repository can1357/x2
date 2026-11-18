# tier: 6
# features: py315, threading, trace
# expect: stdout
# sys.settrace and sys.setprofile are per thread: a function set on one thread never fires on
# another, and each thread reads back its own.
import sys, threading

def g(): return 1
def h(): return 2

seen = []
def tracer(frame, event, arg):
    if event == 'call':
        seen.append((threading.current_thread().name, frame.f_code.co_name))
    return None

ready = threading.Event(); go = threading.Event(); done = threading.Event()
other = []
def worker():
    sys.settrace(None)
    other.append(sys.gettrace() is None)
    ready.set(); go.wait()
    h()
    other.append(sys.gettrace() is None)
    done.set()

t = threading.Thread(target=worker, name="W"); t.start(); ready.wait()
sys.settrace(tracer)
go.set(); done.wait()
g()
mine = sys.gettrace() is tracer
sys.settrace(None)
t.join()
print(sorted(set(c for c in seen if c[1] in ('g', 'h'))), other, mine)

# A trace function set inside a thread stays in that thread.
inner = []
def own():
    sys.settrace(lambda f, e, a: inner.append((threading.current_thread().name, f.f_code.co_name)) if e == 'call' else None)
    g()
    sys.settrace(None)
t = threading.Thread(target=own, name="O"); t.start(); t.join()
g()
print(sorted(set(c for c in inner if c[1] == 'g')), sys.gettrace())

# Profile functions are per thread too.
prof = []
def profiler(frame, event, arg):
    if event == 'call':
        prof.append((threading.current_thread().name, frame.f_code.co_name))
ready.clear(); go.clear(); done.clear()
t = threading.Thread(target=worker, name="P"); t.start(); ready.wait()
sys.setprofile(profiler)
go.set(); done.wait()
g()
sys.setprofile(None)
t.join()
print(sorted(set(c for c in prof if c[1] in ('g', 'h'))))
