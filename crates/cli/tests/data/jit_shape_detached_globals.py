"""Globals of code exec'd into a dict literal, read while the dict changes under hot loops.

A dict literal with constant keys is allocated compact; the names `exec` adds move it to a
private table outside the object, which traces read through the dict. Every line printed is
what the interpreter prints.
"""


def load(namespace, source):
    exec(compile(source, namespace["__name__"], "exec"), namespace)
    return namespace


def fake_len(_sequence):
    return 100


# A loop that is hot long before `change` runs and goes on long after it.
LOOP = """
def loop(n, change):
    s = 0
    for i in range(n):
        if i % 5000 == 2500:
            change(i)
        s += k + len(seq)
    return s
"""


def rebound_from_outside():
    ns = load({"__name__": "rebound", "k": 1, "seq": (1, 2, 3)}, LOOP)
    values = {2500: 10, 7500: 1 << 40, 12500: -4, 17500: 2.5}

    def change(i):
        ns["k"] = values[i]

    return ns["loop"](20000, change)


def deleted_to_builtins():
    ns = load({"__name__": "unshadowed", "k": 1, "seq": (1, 2, 3), "len": fake_len}, LOOP)

    def change(i):
        if i == 2500:
            del ns["len"]
        elif i == 12500:
            ns["len"] = fake_len

    return ns["loop"](20000, change)


def deleted_to_name_error():
    ns = load({"__name__": "deleted", "k": 1, "seq": (1, 2, 3)}, LOOP)
    seen = []

    def change(i):
        seen.append(i)
        if i == 7500:
            del ns["k"]

    try:
        ns["loop"](20000, change)
    except NameError as error:
        seen.append(str(error))
    ns["k"] = 3
    seen.append(ns["loop"](20000, seen.append))
    return seen


def builtin_then_defined():
    ns = load({"__name__": "shadowed", "k": 1, "seq": (1, 2, 3)}, LOOP)

    def change(i):
        if i == 7500:
            ns["len"] = fake_len
        elif i == 17500:
            del ns["len"]

    return ns["loop"](20000, change)


def table_grown_and_rebuilt():
    ns = load({"__name__": "grown", "k": 1, "seq": (1, 2, 3)}, LOOP)

    def change(i):
        if i == 2500:
            for j in range(300):
                ns["pad%d" % j] = j
        elif i == 7500:
            for j in range(0, 300, 2):
                del ns["pad%d" % j]
        elif i == 12500:
            for j in range(400):
                ns["more%d" % j] = j
            ns["k"] = 6
        else:
            ns[i] = "a key that is no str"

    return ns["loop"](20000, change), len(ns)


def cleared_and_redefined():
    ns = load({"__name__": "cleared", "k": 1, "seq": (1, 2, 3)}, LOOP)
    loop = ns["loop"]

    def change(i):
        ns.clear()
        ns["seq"] = (i,) * (i // 2500)
        ns["k"] = i

    return loop(20000, change), sorted(ns)


def cleared_to_name_error():
    ns = load({"__name__": "emptied", "k": 1, "seq": (1, 2, 3)}, LOOP)
    loop = ns["loop"]
    try:
        loop(20000, lambda i: ns.clear())
    except NameError as error:
        return str(error), len(ns)


# A value rebound under a hot loop makes the other arm of `k > 3` hot: its side trace is
# recorded after the change, and later changes reach both traces.
BRANCHY = """
def branchy(n, change):
    s = 0
    for i in range(n):
        if i % 5000 == 2500:
            change(i)
        if k > 3:
            s += k * 2 + extra
        else:
            s += k
    return s
"""


def side_trace_after_a_change():
    ns = load({"__name__": "branchy", "k": 1, "extra": 7}, BRANCHY)

    def change(i):
        if i == 2500:
            ns["k"] = 5
        elif i == 7500:
            ns["late"] = 1
        elif i == 12500:
            ns["extra"] = 40
        else:
            del ns["late"]
            ns["k"] = 2

    return ns["branchy"](20000, change)


# Changes the hot loop makes itself, on every iteration.
INSIDE = """
def subscript(n):
    s = 0
    for i in range(n):
        globals()['k'] = i & 7
        s += k
    return s

def statement(n):
    global k
    s = 0
    for i in range(n):
        k = i & 3
        s += k
    return s

def bump(i):
    global k
    k = i % 5

def stitched(n):
    s = 0
    for i in range(n):
        bump(i)
        s += k
    return s

def poke(i):
    me['k'] = i % 6

def inlined(n):
    s = 0
    for i in range(n):
        poke(i)
        s += k
    return s

def settling(n, change):
    g = globals()
    s = 0
    for i in range(n):
        if i % 5000 == 2500:
            change(i)
        g.setdefault('once', i)
        s += g.pop('gone', 0) + k + once
    return s

def called(n, poke):
    s = 0
    for i in range(n):
        poke(k=i % 9)
        s += k
    return s

def method(n, store):
    s = 0
    for i in range(n):
        store('k', i % 11)
        s += k
    return s

def churn(n):
    g = globals()
    s = 0
    for i in range(n):
        g['t'] = i
        s += t + k
        del g['t']
    return s

def growing(n):
    g = globals()
    s = 0
    for i in range(n):
        g['n%d' % (i % 700)] = i
        s += k + n0
    return s

def shadowing(n, fake):
    g = globals()
    s = 0
    for i in range(n):
        if i & 1:
            del g['len']
        else:
            g['len'] = fake
        s += len(seq)
    return s

def clearing(n):
    g = globals()
    s = 0
    for i in range(n):
        g.clear()
        g['k'] = i & 15
        s += k
    return s

def vanishing(n, box):
    g = globals()
    for i in range(n):
        box[0] = i
        box[1] += k
        if i == n - 100:
            del g['k']
"""


def changed_by_the_loop():
    ns = load({"__name__": "inside", "k": 1, "seq": (1, 2, 3)}, INSIDE)
    ns["me"] = ns
    out = [ns[name](20000) for name in ("subscript", "statement", "stitched", "inlined")]

    def change(i):
        del ns["once"]
        ns["gone"] = i
        if i == 12500:
            for j in range(300):
                ns["pad%d" % j] = j

    out.append(ns["settling"](20000, change))
    for j in range(300):
        del ns["pad%d" % j]
    del ns["once"]
    out.append(ns["called"](20000, ns.update))
    out.append(ns["method"](20000, ns.__setitem__))
    out.append(ns["churn"](20000))
    out.append(ns["growing"](20000))
    out.append(ns["shadowing"](20000, fake_len))
    box = [0, 0]
    try:
        ns["vanishing"](20000, box)
    except NameError as error:
        out.append((box, str(error)))
    out.append(ns["clearing"](20000))
    out.append(sorted(ns))
    return out


# A lazy import is resolved by the first read of its name; one stored over a global a hot
# loop reads must be resolved by the next read.
LAZY = """
lazy import math
lazy import cmath as spare

def lazy_loop(n, change):
    s = 0
    for i in range(n):
        if i % 5000 == 2500:
            change(i)
        s += math.sqrt(k + 3)
    return s
"""


def lazy_import_value():
    ns = load({"__name__": "lazy", "k": 1}, LAZY)
    kinds = [type(ns["math"]).__name__]

    def change(i):
        if i == 7500:
            ns["math"] = ns["spare"]
            kinds.append(type(ns["math"]).__name__)

    total = ns["lazy_loop"](20000, change)
    return total, kinds, type(ns["math"]).__name__, ns["math"].__name__


for case in (
    rebound_from_outside,
    deleted_to_builtins,
    deleted_to_name_error,
    builtin_then_defined,
    table_grown_and_rebuilt,
    cleared_and_redefined,
    cleared_to_name_error,
    side_trace_after_a_change,
    changed_by_the_loop,
    lazy_import_value,
):
    print(case.__name__, case())
