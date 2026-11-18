# tier: 6
# features: threading, _thread, ctypes
# expect: stdout
# A NULL PyThreadState_SetAsyncExc withdraws a post; posts to self and uncaught posts.
import ctypes
import threading

post = ctypes.pythonapi.PyThreadState_SetAsyncExc
post.argtypes = (ctypes.c_ulong, ctypes.py_object)
post.restype = ctypes.c_int
withdraw = ctypes.PYFUNCTYPE(ctypes.c_int, ctypes.c_ulong, ctypes.c_void_p)(
    ("PyThreadState_SetAsyncExc", ctypes.pythonapi)
)


def waiter(go, log):
    go.wait()
    log.append(sum(range(100000)))


go = threading.Event()
log = []
t = threading.Thread(target=waiter, args=(go, log))
t.start()
print("post", post(t.ident, KeyError), "withdraw", withdraw(t.ident, None))
go.set()
t.join()
print("withdrawn", log)
print("unknown ident", withdraw(12345, None))

try:
    post(threading.get_ident(), KeyError)
    for i in range(10):
        pass
    print("not raised")
except KeyError as e:
    print("self raised", repr(e))

hooked = []
threading.excepthook = lambda args: hooked.append((args.exc_type.__name__, args.thread.name))


def forever(started):
    n = 0
    while True:
        n += 1
        if n == 100:
            started.set()


started = threading.Event()
t = threading.Thread(target=forever, args=(started,), name="uncaught")
t.start()
started.wait()
post(t.ident, KeyboardInterrupt)
t.join()
print("excepthook", hooked)
