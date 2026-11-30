"""Containers and algorithms: heapq, bisect, deque, Counter, defaultdict, namedtuple, OrderedDict, ChainMap, graphlib.

Library kernels of docs/roadmap/stdlib-in-rust.md (P0, "Library rows in the micro table"):
one loop per library operation, each run once at the size in KERNELS (about 8 ms under
CPython 3.13, at most about 20 ms under x2 when the plan measured it). Each returns a value
of the operation it times; the row prints a checksum of those values.
"""

import bisect
import collections
import graphlib
import heapq
import operator

_fls = [i / 100 for i in range(100)]; _ints = list(range(0, 1000, 10))
_NT = collections.namedtuple('NT', 'x y z')


def heapq_push_pop(n):
    h = []; pu = heapq.heappush; po = heapq.heappop
    for i in range(n): pu(h, (i * 7919) % 1000)
    for i in range(n): po(h)
    return h


def bisect_float(n):
    b = bisect.bisect
    for i in range(n): b(_fls, 0.37)
    return b(_fls, 0.37)


def bisect_int(n):
    b = bisect.bisect_left
    for i in range(n): b(_ints, i & 511)
    return b(_ints, 300)


def bisect_key(n):
    b = bisect.bisect_left; neg = operator.neg
    for i in range(n // 2): b(_ints, -(i & 511), key=neg)
    return b(_ints, -300, key=neg)


def bisect_insort(n):
    a = []; ins = bisect.insort
    for i in range(n // 4): ins(a, (i * 7919) % 1000)
    return a[:5], len(a)


def deque_append_popleft(n):
    d = collections.deque(); a = d.append; p = d.popleft
    for i in range(n): a(i); p()
    return len(d)


def counter_update(n):
    c = collections.Counter(); w = ['a', 'b', 'c', 'a', 'b', 'a']
    for i in range(n // 8): c.update(w)
    return c.most_common()


def counter_most_common(n):
    c = collections.Counter(range(100))
    for i in range(n // 200): c.most_common(3)
    return c.most_common(3)


def defaultdict_incr(n):
    d = collections.defaultdict(int)
    for i in range(n): d[i & 63] += 1
    return d[0], d[63], len(d)


def namedtuple_new_attr(n):
    for i in range(n): _NT(i, 2, 3).y
    return _NT(n, 2, 3).y


def namedtuple_replace(n):
    t = _NT(1, 2, 3)
    for i in range(n // 4): t._replace(x=i)
    return t._replace(x=5)


def ordereddict_move_to_end(n):
    d = collections.OrderedDict.fromkeys(range(64)); m = d.move_to_end
    for i in range(n): m(i & 63)
    return list(d)[:5]


def chainmap_get(n):
    c = collections.ChainMap({'a': 1}, {'b': 2}, {'c': 3})
    for i in range(n // 2): c['c']
    return c['c']


def graphlib_toposort(n):
    g = {i: {i - 1} for i in range(1, 20)}
    for i in range(n // 500): list(graphlib.TopologicalSorter(g).static_order())
    return list(graphlib.TopologicalSorter(g).static_order())[:5]


KERNELS = (
    (heapq_push_pop, 28_000),
    (bisect_float, 230_000),
    (bisect_int, 140_000),
    (bisect_key, 120_000),
    (bisect_insort, 13_000),
    (deque_append_popleft, 480_000),
    (counter_update, 250_000),
    (counter_most_common, 550_000),
    (defaultdict_incr, 210_000),
    (namedtuple_new_attr, 76_000),
    (namedtuple_replace, 120_000),
    (ordereddict_move_to_end, 400_000),
    (chainmap_get, 88_000),
    (graphlib_toposort, 200_000),
)


def main():
    results = [kernel(n) for kernel, n in KERNELS]
    checksum = 0
    for char in repr(results):
        checksum = (checksum * 31 + ord(char)) % 1_000_000_007
    print(len(results), checksum)


main()
