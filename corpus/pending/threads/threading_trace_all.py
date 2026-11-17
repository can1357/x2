# tier: 4
# features: py315, threading, trace
# expect: stdout
# settrace_all_threads / setprofile_all_threads reach running threads; sys.monitoring
# events are interpreter-wide.
import sys, threading
calls=[]
def tr(frame, event, arg):
    if event=='call': calls.append((threading.current_thread().name, frame.f_code.co_name))
    return None
def g(): pass
ev=threading.Event(); st=threading.Event()
def spin():
    st.set(); ev.wait(); g()
t0=threading.Thread(target=spin, name="T0"); t0.start(); st.wait()
def w2(): g()
threading.settrace_all_threads(tr)
ev.set(); t0.join()
t=threading.Thread(target=w2, name="T2"); t.start(); t.join()
g()
threading.settrace_all_threads(None)
print(sorted(set(c for c in calls if c[1] in ('g','w2','spin','wait'))))
print(threading.gettrace(), sys.gettrace())
pc=[]
def pr(frame, event, arg):
    if event=='call': pc.append((threading.current_thread().name, frame.f_code.co_name))
ev.clear(); st.clear()
t0=threading.Thread(target=spin, name="P0"); t0.start(); st.wait()
threading.setprofile_all_threads(pr)
ev.set(); t0.join()
threading.setprofile_all_threads(None)
print(sorted(set(c for c in pc if c[1] in ('g','spin','wait'))))
# monitoring across threads
m=sys.monitoring; E=m.events
m.use_tool_id(3,"t"); seen=[]
m.register_callback(3,E.PY_START,lambda code,off: seen.append((threading.current_thread().name, code.co_name)))
m.set_events(3,E.PY_START)
t=threading.Thread(target=w2, name="M"); t.start(); t.join()
m.set_events(3,0); m.free_tool_id(3)
print(sorted(set(c for c in seen if c[1] in ('g','w2'))))
