def inc(x):
    return x + 1


def run(n, xs):
    total = 0
    while n:
        total += sum(map(inc, xs))
        n -= 1
    return total


# The shape assertion in jit_trace_shapes checks this loop produced machine code.
xs = [1, 2, 3]
assert run(1024, xs) == 9 * 1024
xs[1] = 7
assert run(7, xs) == 14 * 7
assert run(7, (1, 2, 3)) == 9 * 7
assert run(7, []) == 0
assert run(1, [1 << 70, 2]) == (1 << 70) + 4
assert run(1, [1.5]) == 2.5


# A list store in the *same* compiled loop must invalidate the load-only kernel.
def changing(n, xs):
    i = 0
    total = 0
    while i < n:
        xs[1] = i
        total += sum(map(inc, xs))
        i += 1
    return total


assert changing(1000, [1, 0, 3]) == 1000 * 999 // 2 + 7000


# If an item is not an exact int, replay may start at map, but no __add__ can have run.
# Its append is visible to the live list iterator and takes effect exactly once.
events = []


class Mutate:
    def __add__(self, value):
        events.append(value)
        xs.append(9)
        return 6


xs[:] = [1, Mutate(), 3]
assert run(1, xs) == 2 + 6 + 4 + 10
assert events == [1]


# Preserve the ordinary advancement and exception point of an already observable iterator.
def fail(x):
    events.append(x)
    if x == 2:
        raise ValueError
    return x * 2


saved = inc.__code__
inc.__code__ = fail.__code__
for source in ([1, 2, 3], iter([1, 2, 3])):
    events.clear()
    try:
        run(1, source)
    except ValueError:
        pass
    else:
        raise AssertionError('callback exception suppressed')
    assert events == [1, 2]
    if not isinstance(source, list):
        assert list(source) == [3]
inc.__code__ = saved
assert run(3, [3]) == 12


# Rebinding the staged callee must not leave a virtual value visible to other consumers.
import builtins


def receive(mapped):
    assert type(mapped) is builtins.map
    return next(mapped) * next(mapped)


sum = receive
assert run(1, [2, 3]) == 12
del sum
map = lambda f, args: [42]
assert run(3, [1, 2, 3]) == 126
del map


class Source(list):
    def __iter__(self):
        events.append('iter')
        return iter((7, 3))


events.clear()
assert run(3, Source([0])) == 36
assert events == ['iter'] * 3

# Profiling must still see a Python callback per element after this site has been hot.
import sys

seen = []
def profile(frame, event, arg):
    if event == 'call' and frame.f_code is inc.__code__:
        seen.append(frame.f_locals['x'])

sys.setprofile(profile)
try:
    assert run(2, [1, 2, 3]) == 18
finally:
    sys.setprofile(None)
assert seen == [1, 2, 3, 1, 2, 3]
print('map-sum exits ok')
