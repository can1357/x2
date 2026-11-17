# tier: 1
# features: functions, closures
# expect: stdout
def make_counter(start=0, *, step=1):
    count = start
    def increment(by=None):
        nonlocal count
        count += step if by is None else by
        return count
    def reset():
        nonlocal count
        count = start
    return increment, reset

inc, reset = make_counter(10, step=5)
print(inc(), inc(), inc(by=-1))
reset()
print(inc())
fns = [lambda x, i=i: x + i for i in range(3)]
print([f(10) for f in fns])
late = [lambda: i for i in range(3)]
print([f() for f in late])
print(inc.__code__.co_freevars, inc.__closure__[0].cell_contents)
