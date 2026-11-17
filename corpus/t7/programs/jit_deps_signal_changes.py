# tier: 7
# features: program, jit, signal, invalidation
# expect: stdout
# A signal handler, which runs between two instructions wherever the loop happens to be,
# replaces a method and rebinds a global that a hot loop relies on. Each iteration reads the
# handler's flag before the method and the global, so a set flag means both changes are
# visible: the loop counts any iteration that saw the flag but not the changes.
import signal

class C:
    def get(self):
        return 1

G = 1
swapped = False

def handler(signum, frame):
    global G, swapped
    C.get = lambda self: 2
    G = 2
    swapped = True

signal.signal(signal.SIGUSR1, handler)

def run(n):
    global G, swapped
    c = C()
    bad = 0
    total = 0
    for i in range(n):
        seen = swapped
        v = c.get() + G
        if seen and v != 4:
            bad += 1
        total += v
        if i == n // 2:
            signal.raise_signal(signal.SIGUSR1)
    C.get = lambda self: 1
    G = 1
    swapped = False
    return bad, total > 0

print(run(3000), run(5000))
signal.signal(signal.SIGUSR1, signal.SIG_DFL)
