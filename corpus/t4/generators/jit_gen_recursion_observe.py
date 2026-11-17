# tier: 4
# features: generators, yield_from, jit
# expect: stdout
# A recursive `yield from` chain that inspects its own frames and finished children, and one
# that raises deep inside the chain, both hot.
import sys


def depth_probe(level, limit, out):
    # A delegated chain that observes itself: the running flags and the delegate.
    if level == limit:
        out.append(sys._getframe().f_back is not None)
        yield level
        return
    for step in range(2):
        child = depth_probe(level + 1, limit, out)
        yield from child
        out.append(child.gi_running or child.gi_frame is not None)


observed = []
print("probe", sum(depth_probe(0, 6, observed)), observed.count(True), len(observed))


def raising(level, at):
    for i in range(3):
        if level == at and i == 2:
            raise ValueError(f"deep {level}")
        if level < at:
            yield from raising(level + 1, at)
        else:
            yield i


for attempt in range(40):
    gen = raising(0, 5)
    count = 0
    try:
        for _ in gen:
            count += 1
    except ValueError as error:
        last = (str(error), count)
print("raised", last)
