import gc
import sys

sys.path.insert(0, sys.argv[1])
import t_newref as m

print("start", m.stats())
first = m.make([1, 2])
print("made", type(first).__name__, first.payload, first.serial)
del first
gc.collect()
print("first died", m.stats())

second = m.make("two")
print("revived", type(second).__name__, second.payload, second.serial, m.stats())
print("still usable", isinstance(second, m.Rec), m.tracked(second), second.payload * 2)
holder = [second]
del second
gc.collect()
print("held", holder[0].payload, m.stats())
holder.clear()
gc.collect()
print("second died", m.stats())

# Revive and release in C only, several times over.
print("cycle", m.cycle(4))

# Through a reference cycle: the collector frees the revived object as well.
third = m.make(None)
loop = [third]
loop.append(loop)
third = m.make(loop)
del loop
gc.collect()
print("third", third.serial, type(third.payload).__name__, m.stats())
del third
gc.collect()
print("cycle collected", m.stats())

raw = m.raw("raw")
print("raw", type(raw).__name__, raw.payload, raw.serial)
del raw
gc.collect()
print("raw died", m.stats())
