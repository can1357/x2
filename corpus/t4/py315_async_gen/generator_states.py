# tier: 4
# features: py315, generators, coroutines, async_gen
# expect: stdout
# gi_state/cr_state/ag_state through object lifetimes, athrow() arity, __await__ checks.
def gen():
    yield 1
g = gen()
print(g.gi_state, end=" ")
next(g)
print(g.gi_state, end=" ")
next(g, None)
print(g.gi_state)
async def co():
    return 1
c = co()
print(c.cr_state, end=" ")
try:
    c.send(None)
except StopIteration as stop:
    print(c.cr_state, stop.value)
async def ag():
    yield "item"
a = ag()
print(a.ag_state, end=" ")
try:
    a.asend(None).send(None)
except StopIteration as stop:
    print(a.ag_state, stop.value, end=" ")
try:
    a.aclose().send(None)
except StopIteration:
    print(a.ag_state)
try:
    ag().athrow()
except TypeError as exc:
    print("TypeError", exc)
class BadAwait:
    def __await__(self):
        return 1
async def waiter():
    await BadAwait()
w = waiter()
try:
    w.send(None)
except TypeError as exc:
    print("TypeError", exc)
print(w.cr_state)
