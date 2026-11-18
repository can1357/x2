# tier: 6
# features: threading, signal
# expect: stdout
# A signal sent from another thread while the main thread blocks on a lock runs its handler
# on the main thread and the handler's exception leaves the wait, however the signal's arrival
# interleaves with the start of the wait (a wake between the main thread's last signal check
# and its sleep is not lost).
import signal
import threading


class Woken(Exception):
    pass


def handler(signum, frame):
    raise Woken


signal.signal(signal.SIGUSR1, handler)
main = threading.main_thread().ident
lock = threading.Lock()
woken = 0
for _ in range(300):
    lock.acquire()
    sender = threading.Thread(target=signal.pthread_kill, args=(main, signal.SIGUSR1))
    try:
        sender.start()
        lock.acquire()
    except Woken:
        woken += 1
    sender.join()
    lock.release()
print(woken, lock.locked())
