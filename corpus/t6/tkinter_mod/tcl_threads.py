# tier: 6
# features: tkinter, _tkinter, threading, capi, tcl-oracle-major
# expect: stdout
# A threaded Tcl interpreter: calls from a foreign thread outside mainloop are refused, waiting
# in Tcl's event loop releases the GIL, and callbacks run on the interpreter's thread.
import threading
import tkinter

t = tkinter.Tcl()
errors = []
def other():
    try:
        t.eval('expr {6*7}')
    except RuntimeError as e:
        errors.append(str(e))
th = threading.Thread(target=other)
th.start()
th.join()
print(errors)

counter = []
stop = threading.Event()
started = threading.Event()
def spin():
    started.set()
    while not stop.is_set():
        counter.append(1)
th = threading.Thread(target=spin)
th.start()
started.wait()
fired = []
def timer():
    fired.append(len(counter) > fired_at[0])
    stop.set()
fired_at = []
t.after(300, timer)
fired_at.append(len(counter))
while not fired:
    t.tk.dooneevent(0)
th.join()
print('spinner ran while Tcl waited:', fired)

seen = []
t.createcommand('note', lambda *a: seen.append((threading.current_thread() is threading.main_thread(), a)))
t.tk.call('after', 10, 'note x')
t.tk.call('after', 20, 'note y {z w}')
while len(seen) < 2:
    t.tk.dooneevent(0)
print(seen)
