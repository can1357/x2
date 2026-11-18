# tier: 6
# features: threading, ctypes
# expect: stdout
# ctypes foreign calls release the GIL (not PyDLL ones); callbacks take it back, also from
# a thread C code started.
import ctypes
import threading

libc = ctypes.CDLL(None)
libc.usleep.argtypes = (ctypes.c_uint,)

# A thread blocked in a foreign call lets the main thread run Python meanwhile.
entered = threading.Event()
def sleeper():
    entered.set()
    libc.usleep(300000)
t = threading.Thread(target=sleeper)
t.start()
entered.wait()
spins = 0
while t.is_alive():
    spins += 1
print("main ran while the thread slept in C:", spins > 100)

# A callback from a released call (qsort) runs Python, on several threads at once.
CMP = ctypes.CFUNCTYPE(ctypes.c_int, ctypes.POINTER(ctypes.c_int), ctypes.POINTER(ctypes.c_int))
def compare(a, b):
    return a[0] - b[0]
cmp = CMP(compare)
results = {}
def sorter(n):
    values = (ctypes.c_int * 50)(*[(i * 37 + n) % 50 for i in range(50)])
    libc.qsort(values, len(values), ctypes.sizeof(ctypes.c_int), cmp)
    results[n] = list(values) == sorted(values)
threads = [threading.Thread(target=sorter, args=(n,)) for n in range(4)]
for th in threads:
    th.start()
for th in threads:
    th.join()
print("sorted on every thread:", sorted(results.items()))

# A callback from a thread x2 did not start.
seen = []
START = ctypes.CFUNCTYPE(ctypes.c_void_p, ctypes.c_void_p)
def started(arg):
    seen.append((arg, threading.current_thread().name.startswith("Dummy")))
    return None
start = START(started)
libc.pthread_create.argtypes = (ctypes.POINTER(ctypes.c_void_p), ctypes.c_void_p, START, ctypes.c_void_p)
libc.pthread_join.argtypes = (ctypes.c_void_p, ctypes.c_void_p)
handle = ctypes.c_void_p()
print("pthread_create:", libc.pthread_create(ctypes.byref(handle), None, start, 7))
print("pthread_join:", libc.pthread_join(handle, None))
print("foreign callback:", seen)

# PyDLL functions keep the GIL.
api = ctypes.pythonapi
api.PyGILState_Check.restype = ctypes.c_int
print("PyDLL holds the GIL:", api.PyGILState_Check())
