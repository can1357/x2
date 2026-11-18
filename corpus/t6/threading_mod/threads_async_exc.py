# tier: 6
# features: threading, _thread, ctypes
# expect: stdout
# PyThreadState_SetAsyncExc (through ctypes.pythonapi) raises in another, running thread.
import ctypes
import threading

post = ctypes.pythonapi.PyThreadState_SetAsyncExc
post.argtypes = (ctypes.c_ulong, ctypes.py_object)
post.restype = ctypes.c_int


class Stop(Exception):
    def __init__(self, *args):
        super().__init__(*args)
        self.made_on = threading.current_thread().name


def spinner(started, log):
    n = 0
    try:
        while True:
            n += 1
            if n == 100:
                started.set()
    except BaseException as e:
        log.append((type(e).__name__, str(e), getattr(e, "made_on", None)))


def run(exc, name):
    started = threading.Event()
    log = []
    t = threading.Thread(target=spinner, args=(started, log), name=name, daemon=True)
    t.start()
    started.wait()
    print(name, "posted", post(t.ident, exc))
    t.join()
    print(name, "alive", t.is_alive(), log)


run(Stop, "class")
run(KeyError, "builtin")
run(Stop("instance"), "instance")
run(None, "none")
run(42, "int")
print("unknown ident", post(12345, Stop))
