# tier: 6
# features: threading, signal, os, socket, select
# expect: stdout
# PEP 475 with the GIL released: the main thread blocked in os.read, recv, select or a lock
# gets a signal from another thread; its handler runs on the main thread, and the blocked call
# either propagates the handler's exception or resumes waiting until a thread supplies data.
import os
import select
import signal
import socket
import threading

pause = threading.Event().wait
main = threading.get_ident()
hits = []


def handler(signum, frame):
    hits.append(threading.get_ident() == main)
    if len(hits) == 1:
        raise KeyError("from handler")


def poke(then=None):
    pause(0.05)
    signal.pthread_kill(main, signal.SIGUSR1)
    pause(0.05)
    if then:
        then()


signal.signal(signal.SIGUSR1, handler)
r, w = os.pipe()
t = threading.Thread(target=poke)
try:
    t.start()
    os.read(r, 10)
except KeyError as error:
    print("interrupted", error)
t.join()
a, b = socket.socketpair()
lock = threading.Lock()
lock.acquire()
calls = [
    ("read", lambda: os.read(r, 10), lambda: os.write(w, b"pipe")),
    ("recv", lambda: b.recv(10), lambda: a.send(b"sock")),
    ("select", lambda: select.select([r], [], [], 30)[0] == [r] and os.read(r, 10), lambda: os.write(w, b"sel")),
    ("lock", lambda: lock.acquire(timeout=30), lock.release),
]
for name, call, supply in calls:
    t = threading.Thread(target=poke, args=(supply,))
    t.start()
    print(name, call())
    t.join()
print(hits)
for f in (r, w):
    os.close(f)
a.close()
b.close()
