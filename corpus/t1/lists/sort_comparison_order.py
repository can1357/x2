# tier: 1
# features: lists, list, sort
# expect: stdout
import random

log = []


class K:
    def __init__(self, v):
        self.v = v

    def __lt__(self, other):
        log.append((self.v, other.v))
        return self.v < other.v


def run(values, **kw):
    log.clear()
    items = [K(v) for v in values]
    items.sort(**kw)
    print([k.v for k in items], len(log), log[:12])


run([3, 1, 2])
run([1, 2, 3, 4, 5])
run([5, 4, 3, 2, 1])
run([2, 2, 1, 1, 3, 3, 0])
run([3, 2, 2, 3, 4, 1])
run([1, 2, 3], reverse=True)
rng = random.Random(7)
for size in (10, 65, 300):
    values = [rng.randrange(size // 2 + 1) for _ in range(size)]
    log.clear()
    items = [K(v) for v in values]
    items.sort()
    print(size, len(log), sum(a * 31 + b for a, b in log) % 1000003)
    log.clear()
    items = [K(v) for v in values]
    items.sort(reverse=True)
    print(size, len(log), sum(a * 31 + b for a, b in log) % 1000003)
runs = list(range(200)) + list(range(100, 0, -1)) + [rng.randrange(50) for _ in range(150)]
log.clear()
items = [K(v) for v in runs]
items.sort()
print(len(log), sum(a * 31 + b for a, b in log) % 1000003)
