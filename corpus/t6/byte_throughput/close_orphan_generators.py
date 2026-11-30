# tier: 6
# features: generators, finally, close, finalization
# expect: stdout
# Closing a generator finalizes the suspended generator only its frame held (a `for`
# loop's iterator), as CPython's reference counting does at once; one still referenced
# elsewhere stays suspended until it is closed itself. A finished generator's frame object
# no longer belongs to it.
import sys
events = []

def inner(tag):
    try:
        yield tag + "-1"
        yield tag + "-2"
    finally:
        events.append(tag + " finally")

def wrap(tag):
    for item in inner(tag):
        yield item

shared = inner("shared")

def wrap_shared():
    for item in shared:
        yield item

for make in (lambda: wrap("loop"), wrap_shared):
    g = make()
    print(next(g))
    g.close()
    print("closed", events)
print(next(shared))
shared.close()
print(events)

def outer():
    try:
        yield from inner("delegate")
    finally:
        events.append("outer finally")

g = outer()
next(g)
g.close()
print(events[-2:])

def frames():
    a = 1
    yield sys._getframe()
    b = 2

g = frames()
frame = next(g)
print(frame.f_generator is g, g.gi_frame is frame)
g.close()
print(frame.f_generator, g.gi_frame, sorted(frame.f_locals.items()), frame.f_lineno)
frame.clear()
print(dict(frame.f_locals))
