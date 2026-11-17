# tier: 6
# features: threading, _thread, sys
# expect: stdout
# Uncaught exceptions in threads reach threading.excepthook or sys.unraisablehook.
import threading
import _thread
import sys


def hook(args):
    print("hook:", args.exc_type.__name__, args.exc_value, args.thread.name)


threading.excepthook = hook


def boom():
    raise ValueError("bad")


t = threading.Thread(target=boom, name="T1")
t.start()
t.join()
t = threading.Thread(target=sys.exit, args=(3,), name="T2")
t.start()
t.join()
print("after SystemExit", t.is_alive())
fin = _thread.allocate_lock()
fin.acquire()


def unraisable(u):
    print("unraisable:", type(u.exc_value).__name__, u.err_msg.startswith("Exception ignored in thread started by"))
    fin.release()


sys.unraisablehook = unraisable


def raw():
    raise KeyError("k")


_thread.start_new_thread(raw, ())
fin.acquire()
done = _thread.allocate_lock()
done.acquire()
_thread.start_new_thread(lambda: (done.release(), sys.exit(1)), ())
done.acquire()
print("done")
