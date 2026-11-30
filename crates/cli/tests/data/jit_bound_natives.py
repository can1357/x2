# Bound builtin methods in traces: kept in an instance attribute and called through a method
# load (an inline instance and one with a dict), bound by an attribute load of a native
# method and called directly or with a `*` pack, the attribute replaced or deleted in the
# middle of the loop, the receiver's type changing, and a `**` pack (not traced).
import threading


class Holder:
    def __init__(self, lock, items):
        self.lock = lock
        self.owned = getattr(lock, "_is_owned", lock.locked)
        self.push = items.append
        self.items = items


class Wide(Holder):
    def __init__(self, lock, items):
        super().__init__(lock, items)
        for k in range(12):
            setattr(self, f"extra{k}", k)


def calls(holder, n):
    out = []
    for i in range(n):
        holder.lock.acquire()
        out.append(holder.owned())
        holder.push(i)
        exit = holder.lock.__exit__
        exit(*(None, None, None))
        if i == n // 2:
            holder.owned = lambda: "replaced"
        if i == 3 * n // 4:
            del holder.owned
            holder.owned = holder.lock.locked
    return out[:2], out[n // 2 + 1], out[-1], len(holder.items), holder.items[-1]


for kind in (Holder, Wide):
    for lock in (threading.Lock(), threading.RLock()):
        print(kind.__name__, type(lock).__name__, calls(kind(lock, []), 400))


def star(n):
    lock = threading.RLock()
    total = 0
    for i in range(n):
        acquire = lock.acquire
        args = (True,) if i % 3 else ()
        total += acquire(*args)
        try:
            lock.__exit__(*(None,) * (3 if i != n - 1 else 2))
        except TypeError as error:
            print("star", type(error).__name__)
            lock.release()
        try:
            acquire(**{"blocking": False})
        finally:
            lock.release()
    return total, lock._is_owned()


print("star", star(300))
