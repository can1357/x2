# tier: 6
# features: threading, atexit
# expect: stdout
# At exit the non-daemon threads are joined before atexit runs; a blocked daemon thread does not stop the exit.
import threading
import atexit

blocker = threading.Event()
started = threading.Event()


def forever():
    started.set()
    blocker.wait()


d = threading.Thread(target=forever, daemon=True)
d.start()
started.wait()
gate = threading.Event()
order = []


def late():
    gate.wait()
    print("non-daemon finished", order)


n = threading.Thread(target=late)
n.start()
atexit.register(lambda: print("atexit after the join"))
order.append("main done")
print("main end", d.daemon, n.daemon)
gate.set()
