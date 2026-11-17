# tier: 4
# features: py315, lazy_import, generators
# expect: stdout
# A generator resolves a lazy import only when it reaches the use.
import os, sys, tempfile
tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
def write(name, text):
    with open(os.path.join(tmp.name, name), "w") as handle:
        handle.write(text)
write("lg_mod.py", "print('lg_mod loads')\ndef double(x):\n    return 2 * x\n")
write("lg_bad.py", "raise KeyError('lg_bad')\n")
lazy import lg_mod
lazy import lg_bad
def gen():
    yield "before"
    yield lg_mod.double(21)
    yield "after"
g = gen()
print(next(g), "lg_mod" in sys.modules)
print(next(g), "lg_mod" in sys.modules)
print(next(g))
def failing():
    yield 1
    yield lg_bad
    yield 3
f = failing()
print(next(f))
try:
    next(f)
except KeyError as exc:
    print("KeyError", exc, "|", exc.__cause__)
print(next(f, "exhausted"))
def run(coro):
    try:
        coro.send(None)
    except StopIteration as stop:
        return stop.value
async def coro():
    return lg_mod.double(5)
print(run(coro()))
