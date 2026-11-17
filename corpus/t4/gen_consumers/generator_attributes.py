# tier: 4
# features: generators, introspection
# expect: stdout
def gen():
    yield 1

g = gen()
print(g.__name__, g.__qualname__, g.gi_running, g.gi_suspended, g.gi_frame is not None)
next(g)
print(g.gi_suspended, g.gi_yieldfrom)
list(g)
print(g.gi_frame, g.gi_suspended)
def outer():
    yield from inner()
def inner():
    yield 1
o = outer()
next(o)
print(o.gi_yieldfrom.__name__)
g.__name__ = "renamed"
print(g.__name__)
