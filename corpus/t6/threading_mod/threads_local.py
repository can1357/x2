# tier: 6
# features: threading
# expect: stdout
# threading.local keeps one namespace per thread; a subclass runs __init__ again in each thread.
import threading

data = threading.local()
data.x = "main"
seen = {}


def visit(i):
    before = hasattr(data, "x")
    data.x = i
    seen[i] = (before, data.x, sorted(data.__dict__))


ts = [threading.Thread(target=visit, args=(i,)) for i in range(3)]
for t in ts:
    t.start()
for t in ts:
    t.join()
print(data.x, sorted(seen.items()))


class Counter(threading.local):
    def __init__(self, start):
        self.value = start


c = Counter(10)
c.value += 1
values = []


def bump():
    c.value += 5
    values.append(c.value)


t = threading.Thread(target=bump)
t.start()
t.join()
print(c.value, values)
try:
    threading.local(1)
except TypeError as e:
    print(e)
try:
    data.__dict__ = {}
except AttributeError as e:
    print(type(e).__name__)
del data.x
print(hasattr(data, "x"), data.__dict__)
