"""Functional tools: functools, itertools, operator, sorted with a key, contextlib.

Library kernels of docs/roadmap/stdlib-in-rust.md (P0, "Library rows in the micro table"):
one loop per library operation, each run once at the size in KERNELS (about 8 ms under
CPython 3.13, at most about 20 ms under x2 when the plan measured it). Each returns a value
of the operation it times; the row prints a checksum of those values.
"""

import contextlib
import functools
import itertools
import operator

_people = [(i % 7, i) for i in range(50)]
def _add3(a, b, c): return a + b + c
@functools.lru_cache(maxsize=128)
def _cached(x): return x * 2
class _CP:
    @functools.cached_property
    def v(self): return 1
@functools.singledispatch
def _sd(x): return 0
@_sd.register
def _(x: int): return 1
@functools.wraps(_add3)
def _wrapped(*a, **kw): return _add3(*a, **kw)
@contextlib.contextmanager
def _cm(): yield 1


def functools_partial_call(n):
    p = functools.partial(_add3, 1, 2)
    for i in range(n): p(i)
    return p(5)


def functools_lru_cache_hit(n):
    for i in range(n): _cached(i & 63)
    return _cached.cache_info()


def functools_reduce(n):
    r = functools.reduce; add = operator.add; xs = list(range(10))
    for i in range(n // 10): r(add, xs)
    return r(add, xs)


def functools_cached_property(n):
    o = _CP()
    for i in range(n): o.v
    return o.v


def functools_singledispatch(n):
    for i in range(n // 2): _sd(i)
    return _sd(1), _sd('x')


def functools_wraps_call(n):
    for i in range(n): _wrapped(i, 2, 3)
    return _wrapped.__name__, _wrapped(1, 2, 3)


def itertools_chain_islice(n):
    ch = itertools.chain; isl = itertools.islice; xs = [1, 2, 3]
    for i in range(n // 4):
        for v in isl(ch(xs, xs), 4): pass
    return list(isl(ch(xs, xs), 4))


def itertools_product(n):
    for i in range(n // 16):
        for a, b in itertools.product((1, 2, 3, 4), repeat=2): pass
    return list(itertools.product((1, 2), repeat=2))


def itertools_accumulate_groupby(n):
    xs = [1, 1, 2, 2, 3, 3, 4, 4]
    for i in range(n // 8):
        for kk, g in itertools.groupby(itertools.accumulate(xs)): pass
    return [kk for kk, g in itertools.groupby(itertools.accumulate(xs))]


def itertools_combinations_permutations(n):
    xs = (1, 2, 3, 4)
    for i in range(n // 20):
        for c in itertools.combinations(xs, 2): pass
        for c in itertools.permutations(xs, 2): pass
    return list(itertools.combinations(xs, 2)), list(itertools.permutations(xs, 2))[:3]


def sorted_itemgetter(n):
    key = operator.itemgetter(0)
    for i in range(n // 50): sorted(_people, key=key)
    return sorted(_people, key=key)[:3]


def operator_attrgetter_methodcaller(n):
    ag = operator.attrgetter('real'); mc = operator.methodcaller('bit_length')
    for i in range(n): ag(i); mc(i)
    return ag(5), mc(1000)


def contextlib_contextmanager(n):
    for i in range(n // 2):
        with _cm() as v: pass
    return v


def contextlib_suppress_exitstack(n):
    for i in range(n // 4):
        with contextlib.suppress(KeyError): pass
        with contextlib.ExitStack() as st: st.callback(int)
    return n


KERNELS = (
    (functools_partial_call, 200_000),
    (functools_lru_cache_hit, 300_000),
    (functools_reduce, 740_000),
    (functools_cached_property, 590_000),
    (functools_singledispatch, 120_000),
    (functools_wraps_call, 110_000),
    (itertools_chain_islice, 230_000),
    (itertools_product, 490_000),
    (itertools_accumulate_groupby, 170_000),
    (itertools_combinations_permutations, 380_000),
    (sorted_itemgetter, 380_000),
    (operator_attrgetter_methodcaller, 250_000),
    (contextlib_contextmanager, 39_000),
    (contextlib_suppress_exitstack, 42_000),
)


def main():
    results = [kernel(n) for kernel, n in KERNELS]
    checksum = 0
    for char in repr(results):
        checksum = (checksum * 31 + ord(char)) % 1_000_000_007
    print(len(results), checksum)


main()
