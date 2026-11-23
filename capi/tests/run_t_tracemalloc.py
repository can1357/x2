import gc
import sys
import tracemalloc

sys.path.insert(0, sys.argv[1])
import t_tracemalloc as m


class Thing:
    def __init__(self):
        self.payload = [0] * 1000


def make_things():
    return [Thing() for _ in range(200)]


print("not tracing", m.track(7, 4096, 1000), m.untrack(7, 4096))
print("memory off", tracemalloc.get_traced_memory(), tracemalloc.get_tracemalloc_memory())
tracemalloc.start(5)
print("tracing", tracemalloc.is_tracing(), tracemalloc.get_traceback_limit())
before = tracemalloc.take_snapshot()
things = make_things()
current, peak = tracemalloc.get_traced_memory()
print("grew", current > 200 * 8000, peak >= current)
print("table memory", tracemalloc.get_tracemalloc_memory() > 0)
tb = tracemalloc.get_object_traceback(things[0])
print("object traceback", tb is not None)
if tb is not None:
    names = [frame.filename.rsplit("/", 1)[-1] for frame in tb]
    print("frames", names[-1], len(tb) <= 5)
after = tracemalloc.take_snapshot()
stats = after.compare_to(before, "filename")
top = stats[0]
print("top", top.traceback[0].filename.rsplit("/", 1)[-1], top.size_diff > 200 * 8000)
print("track", m.track(7, 4096, 12345), m.track(7, 4096, 54321))
snap = tracemalloc.take_snapshot()
mine = snap.filter_traces([tracemalloc.DomainFilter(True, 7)])
print("domain", [t.size for t in mine.traces])
print("untrack", m.untrack(7, 4096), m.untrack(7, 4096))
del things, before, after, stats, top, snap, mine
for _ in range(3):
    gc.collect()
current_after, peak_after = tracemalloc.get_traced_memory()
print("freed", current_after < current // 2, peak_after >= peak)
tracemalloc.reset_peak()
print("reset peak", tracemalloc.get_traced_memory()[1] < peak)
tracemalloc.clear_traces()
print("cleared", tracemalloc.get_object_traceback(tb) is None)
tracemalloc.stop()
print("stopped", tracemalloc.is_tracing(), tracemalloc.get_traced_memory())


def raw_sizes():
    return sorted(t.size for t in tracemalloc.take_snapshot().traces
                  if t.domain == 0 and t.size >= 1_000_000)


tracemalloc.start()
m.raw_block(1234567)
assert raw_sizes() == [1234567]
try:
    m.raw_block(sys.maxsize + 1)
except MemoryError:
    pass
else:
    raise AssertionError("oversized raw realloc succeeded")
assert raw_sizes() == [1234567]
m.raw_block(2345678)
assert raw_sizes() == [2345678]
m.raw_block(0)
assert raw_sizes() == []
m.raw_block(1234567, True)
assert raw_sizes() == [1234567]
m.raw_block(0)
assert raw_sizes() == []
tracemalloc.stop()
