# tier: 4
# features: py315, frozendict, generators, iterators
# expect: stdout
# frozendict iteration from generators; snapshots never change mid-iteration.
def evolve(state, steps):
    for step in range(steps):
        state = state | {"step": step, f"k{step}": step * step}
        yield state
history = list(evolve(frozendict(start=True), 3))
for snap in history:
    print(snap)
print(history[0] is history[1], all(isinstance(s, frozendict) for s in history))
def keys_lazily(fd):
    for key in fd:
        yield key
        yield fd[key]
print(list(keys_lazily(frozendict(a=1, b=2))))
it = iter(frozendict(x=1, y=2))
gen = (k * 2 for k in it)
print(next(gen), list(it), list(gen))
def send_merge():
    acc = frozendict()
    while True:
        update = yield acc
        if update is None:
            return acc
        acc = acc | update
s = send_merge()
next(s)
print(s.send({"a": 1}), s.send(frozendict(b=2)))
try:
    s.send(None)
except StopIteration as stop:
    print("final", stop.value)
