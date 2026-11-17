# tier: 4
# features: generators, send, errors
# expect: stdout
def g():
    x = yield 1
    print("x =", x)
    yield 2

gen = g()
try:
    gen.send("too early")
except TypeError as error:
    print("TypeError:", error)
print(gen.send(None), gen.send("value"))
try:
    next(gen)
except StopIteration:
    print("done")
running = None
def reentrant():
    yield next(running)
running = reentrant()
try:
    next(running)
except ValueError as error:
    print("ValueError:", error)
