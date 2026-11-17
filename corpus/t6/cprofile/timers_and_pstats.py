# tier: 6
# features: cprofile
# expect: stdout
import _lsprof
import cProfile
import pstats


def fib(n):
    return n if n < 2 else fib(n - 1) + fib(n - 2)


def gen(n):
    for i in range(n):
        yield i


def work():
    items = []
    for i in range(5):
        items.append(len(str(i)))
    total = sum(gen(4))
    sorted(items)
    return fib(6) + total


def label(code):
    if isinstance(code, str):
        return code
    return f"{code.co_name}"


# Integer timer with a time unit: totals are ticks * timeunit.
ticks = iter(range(0, 10_000, 10))
timed = _lsprof.Profiler(lambda: next(ticks), 0.5)
timed.enable()
fib(3)
timed.disable()
for entry in timed.getstats():
    if label(entry.code) == "fib":
        print("fib", entry.callcount, entry.reccallcount, entry.totaltime > 0)

# Another tool holding the profiler id.
import sys
sys.monitoring.use_tool_id(2, "other")
try:
    _lsprof.Profiler().enable()
except ValueError as error:
    print("ValueError:", error)
sys.monitoring.free_tool_id(2)

# cProfile + pstats, keyed by function name only.
p = cProfile.Profile()
p.runcall(work)
stats = pstats.Stats(p)
for (file, line, name), (cc, nc, tt, ct, callers) in sorted(stats.stats.items(), key=lambda kv: kv[0][2]):
    print(name, cc, nc, len(callers))
