import gc
import sys

sys.path.insert(0, sys.argv[1])
import t_handover as m


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except Exception as error:
        print(label, "!!", type(error).__name__, error)


# Fresh tuples nobody in C keeps: values survive collections.
kept = [m.fresh(i) for i in range(200)]
gc.collect()
show("fresh", lambda: (kept[0], kept[199], sum(a + b for a, b in kept)))

# Tuples holding an object C still references.
for _ in range(100):
    t = m.with_held()
gc.collect()
show("with_held", lambda: (t, m.held_is(t[0]), m.held_is(t[1][0]), m.get_held()))
values = [m.get_held() for _ in range(100)]
gc.collect()
show("held identity", lambda: (all(m.held_is(v) for v in values), m.get_held() + b"!"))

# A module-level cached tuple, returned with a new reference.
cached = [m.cached() for _ in range(50)]
gc.collect()
show("cached", lambda: (cached[0], cached[0] is cached[49], m.cached_is(cached[0]),
                        m.cached_is(m.cached())))

# Struct sequence results.
pairs = [m.pair(i) for i in range(50)]
gc.collect()
show("pairs", lambda: (pairs[3], pairs[3].count, pairs[49].ratio, type(pairs[0]).__name__))

# An iterator reusing its result tuple when it holds the only reference.
it = m.counter(6)
items = list(it)
show("counter list", lambda: items)
show("counter for", lambda: [a + b for a, b in m.counter(5)])
it = m.counter(5)
seen = []
for pair in it:
    seen.append(pair)
show("counter kept", lambda: seen)
it = m.counter(4)
first = next(it)
second = next(it)
show("counter next", lambda: (first, second, first is second))
it = m.counter(1000)
total = 0
for a, b in it:
    total += b - a
show("counter unpack", lambda: total)

# Numbers made and dropped in a C loop, some kept by a list and read after their release.
kept, total, seven = m.numbers(5000)
gc.collect()
show("numbers", lambda: (len(kept), kept[:3], kept[-1], total, seven))

# Bound methods made by a C tp_getattro on every access.
p = m.Probe()
show("probe hits", lambda: [p.hit() for _ in range(1000)][-3:])
bound = p.hit
gc.collect()
show("probe bound", lambda: (bound(), bound.__self__ is p, bound.__name__, p.hit()))
hits = [p.hit for _ in range(100)]
gc.collect()
show("probe kept", lambda: ([h() for h in hits][-1], all(h.__self__ is p for h in hits)))

# C calls in hot loops (traced under the JIT): METH_O and METH_NOARGS through a C
# tp_getattro, keywords, and an error raised every thousandth call.
same = 0
errors = 0
for i in range(3000):
    same += m.held_is(b"held") is False
    same += p.hit() > 0
    try:
        m.keyword(low=i if i % 1000 else "x", high=1)
    except TypeError:
        errors += 1
show("traced calls", lambda: (same, errors, p.hit()))

# Borrowed keyword values used after the parse (_decimal's Context(Emin=-9)).
show("keyword", lambda: [m.keyword(low=-9 - i, high=5000 + i) for i in range(3)])
