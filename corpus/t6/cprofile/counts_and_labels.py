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


profiler = _lsprof.Profiler()
profiler.enable()
work()
profiler.disable()
rows = []
for entry in profiler.getstats():
    calls = sorted(
        (label(sub.code), sub.callcount, sub.reccallcount) for sub in entry.calls or ()
    )
    rows.append((label(entry.code), entry.callcount, entry.reccallcount, calls))
for row in sorted(rows):
    print(row)
print(type(profiler.getstats()[0]).__name__, _lsprof.profiler_subentry.n_fields)
