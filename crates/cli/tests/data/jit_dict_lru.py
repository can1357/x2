# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress %s
# STDOUT: dict lru ok
from collections import OrderedDict


def check(ok, what):
    if not ok:
        raise AssertionError(what)


def model(keys, size):
    """The same LRU on a list: recency order, hits counted."""
    order = []
    hit = 0
    for k in keys:
        if k in order:
            order.remove(k)
            hit += 1
        elif len(order) >= size:
            del order[0]
        order.append(k)
    return hit, order


def lcg_keys(n, mod):
    s = 1
    keys = []
    for _ in range(n):
        s = (s * 1103515245 + 12345) % 2147483648
        keys.append(s % mod)
    return keys


def dict_lru(keys, size):
    """Delete and re-insert to move a key to the back; `next(iter(d))` evicts the oldest."""
    d = {}
    hit = 0
    for i, k in enumerate(keys):
        if k in d:
            v = d[k]
            del d[k]
            d[k] = v
            hit += 1
        else:
            if len(d) >= size:
                del d[next(iter(d))]
            d[k] = i
    return hit, list(d)


def odict_lru(keys, size):
    d = OrderedDict()
    hit = 0
    for i, k in enumerate(keys):
        if k in d:
            d.move_to_end(k, last=True)
            hit += 1
        elif len(d) == size:
            d.popitem(last=False)
        d[k] = d.get(k, i)
    return hit, list(d)


def str_lru(keys, size):
    """String keys, `dict.get` with a default on hits and misses."""
    d = {}
    hit = 0
    for k in keys:
        name = "k%d" % k
        if d.get(name, None) is not None:
            del d[name]
            hit += 1
        elif len(d) >= size:
            del d[next(iter(d))]
        d[name] = k
    return hit, [int(name[1:]) for name in d]


keys = lcg_keys(4000, 97)
expected = model(keys, 40)
check(dict_lru(keys, 40) == expected, "dict LRU")
check(odict_lru(keys, 40) == expected, "OrderedDict LRU")
check(str_lru(keys, 40) == expected, "str-key LRU")


def equal_keys(n):
    """`in` and `get` find equal keys that are not the probed object: 1.0 and True for 1."""
    d = {1.0: "float", 2: "int"}
    od = OrderedDict([(True, "bool"), (3, "three")])
    found = 0
    for i in range(n):
        if 1 in d:
            found += 1
        if d.get(1) == "float":
            found += 1
        if 1 in od and od.get(1) == "bool":
            found += 1
        if (i % 4) in d:
            found += 1
    return found


# 1 and 2 of every four `i % 4` are keys.
check(equal_keys(400) == 400 * 3 + 200, "equal keys of other types")


def front_after_deletes(n):
    """The first key after many front deletions, and iterators that see a size change."""
    d = dict.fromkeys(range(n))
    firsts = 0
    for i in range(n - 1):
        del d[i]
        firsts += next(iter(d))
    it = iter(d)
    d[-1] = None
    try:
        next(it)
        changed = False
    except RuntimeError:
        changed = True
    empty = iter({})
    try:
        next(empty)
        stopped = False
    except StopIteration:
        stopped = True
    return firsts, changed, stopped


n = 300
check(front_after_deletes(n) == (sum(range(1, n)), True, True), "front of a dict with leading holes")


def values_front(n):
    d = {i: i * 2 for i in range(50)}
    total = 0
    for i in range(n):
        k = next(iter(d))
        total += next(iter(d.values()))
        del d[k]
        d[k] = k * 2
    return total, list(d)[:3]


check(values_front(120) == (sum((i % 50) * 2 for i in range(120)), [20, 21, 22]), "values iterator front")

print("dict lru ok")
