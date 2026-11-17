# tier: 4
# features: py315, types, coroutines
# expect: stdout
# types.coroutine wrappers expose gi_state and cr_state in 3.15.
import types
def gen():
    yield 1
    yield 2
@types.coroutine
def wrapped():
    return gen()
class Iter:
    def __init__(self):
        self.it = iter([10, 20])
    def __iter__(self):
        return self
    def __next__(self):
        return next(self.it)
    def send(self, v):
        return next(self.it)
@types.coroutine
def wrapped_iter():
    return Iter()
w = wrapped()
print(type(w).__name__)
print(w.gi_state if hasattr(w, "gi_state") else "-", w.cr_state if hasattr(w, "cr_state") else "-")
print(w.send(None), w.gi_state, w.cr_state)
print(w.send(None), w.gi_state, w.cr_state)
try:
    w.send(None)
except StopIteration:
    print("stopped", w.gi_state, w.cr_state)
w2 = wrapped_iter()
print(type(w2).__name__, hasattr(w2, "cr_state"))
print(w2.send(None))
