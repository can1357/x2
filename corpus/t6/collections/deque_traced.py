# tier: 6
# features: collections, jit
# expect: stdout
# deque's endpoint operations, len() and truth in traced code and inlined methods (its trace
# bodies): a drained queue, popleft raising inside an inlined method, maxlen dropping items, a
# subclass with its own __bool__ and __len__, and a keyword call taking the ordinary path.
from collections import deque
class Q:
    def __init__(self, maxlen=None):
        self.items = deque(maxlen=maxlen)
    def put(self, x):
        self.items.append(x)
    def get(self):
        return self.items.popleft()
    def empty(self):
        return not self.items
    def size(self):
        return len(self.items)
class Odd(deque):
    def __len__(self):
        return 7
    def __bool__(self):
        return False
def drain(q, n):
    t = 0
    for i in range(n):
        q.put(i)
        if i % 3 == 0:
            q.put(-i)
        while not q.empty() and q.size() > 2:
            t += q.get()
    while q.items:
        t += q.get()
    try:
        q.get()
    except IndexError as e:
        t = (t, str(e))
    return t
def ends(n):
    d = deque()
    t = 0
    for i in range(n):
        d.appendleft(i)
        d.append(i * 2)
        if len(d) > 5:
            t += d.pop() - d.popleft()
    return t, len(d), list(d)
def subclass(n):
    d = Odd()
    t = 0
    for i in range(n):
        d.append(i)
        t += len(d) + (1 if d else 0)
    return t, list(d)[:3]
for n in (4, 100, 2000):
    print(n, drain(Q(), n), drain(Q(maxlen=3), n), ends(n), subclass(n))
try:
    deque().append(x=1)
except TypeError as e:
    print(e)
