import sys
import types

sys.path.insert(0, sys.argv[1])
import t_trace_foreign as m


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except Exception as error:
        print(label, "!!", type(error).__name__, error)


class Box:
    def __init__(self):
        self.x = 0


counter = 0


def tick():
    global counter
    counter += 1
    return counter


def items(n):
    lst = [0]
    seen = 0
    for _ in range(n):
        before = lst[0]
        m.bump_item(lst)
        seen += lst[0] - before
    return seen, lst


def attrs(n):
    box = Box()
    seen = 0
    for _ in range(n):
        before = box.x
        m.bump_attr(box)
        seen += box.x - before
    return seen, box.x


def keys(n):
    d = {"k": 0}
    seen = 0
    for i in range(n):
        before = d["k"]
        m.store_key(d, i + 1)
        seen += d["k"] - before
    return seen, d


def globals_(n):
    seen = 0
    for _ in range(n):
        before = counter
        m.call_back(tick)
        seen += counter - before
    return seen, counter


def raising(n):
    caught = 0
    total = 0
    for i in range(1, n):
        try:
            total += m.check(i)
        except ValueError:
            caught += 1
    return caught, total


class Sub(m.Counter):
    pass


def counters(n):
    # Method descriptors of every calling convention with receivers of two types.
    a, b = m.Counter(), Sub()
    out = 0
    for i in range(n):
        o = a if i % 3 else b
        out += o.inc() + o.add(2) + o.addv(1, i % 4) + o.addf(1, 2, 3)
        out += m.Counter.inc(o) + m.Counter.addv(o, 1)
    return out, a.inc(), b.inc()


def misuse(n):
    # A receiver the descriptor does not take, now and then.
    inc = m.Counter.inc
    c = m.Counter()
    errors = []
    for i in range(n):
        try:
            inc(c if i % 100 else i)
        except TypeError as error:
            errors.append(str(error))
    return len(errors), errors[-1], c.inc()


class Mod(types.ModuleType):
    pass


def module_class(n):
    # The module a module function is bound to changes its class halfway.
    seen = {}
    for i in range(n):
        if i == n // 2:
            m.__class__ = Mod
        name = m.self_type()
        seen[name] = seen.get(name, 0) + 1
    m.__class__ = types.ModuleType
    return seen


def varargs(n):
    total = 0
    for i in range(n):
        total += m.count_args() + m.count_args(i) + m.count_args(i, 1, "x")
    return total


# Several rounds so that the loops are compiled, then run compiled.
for round_ in range(3):
    show(f"items {round_}", lambda: items(5000))
    show(f"attrs {round_}", lambda: attrs(5000))
    show(f"keys {round_}", lambda: keys(5000))
    show(f"globals {round_}", lambda: globals_(5000))
    show(f"raising {round_}", lambda: raising(5000))
    show(f"counters {round_}", lambda: counters(5000))
    show(f"misuse {round_}", lambda: misuse(5000))
    show(f"module_class {round_}", lambda: module_class(5000))
    show(f"varargs {round_}", lambda: varargs(5000))


# A Python callback inside a traced C call turns profiling on: the C calls that follow in
# the same iteration, and the next iterations, report their events as in CPython.
events = []


def profiler(frame, event, arg):
    if event.startswith("c_"):
        events.append((event, getattr(arg, "__name__", "?")))
    else:
        events.append((event, frame.f_code.co_name))


switch = {"at": 0, "seen": 0}


def maybe_switch():
    # Decided inside the callback, so the loop's own code takes the same path every
    # iteration and stays compiled up to the switch.
    switch["seen"] += 1
    if switch["seen"] == switch["at"]:
        sys.setprofile(profiler)
    return 0


def profiled(n, at):
    switch["at"] = at
    switch["seen"] = 0
    lst = [0]
    for i in range(1, n):
        m.call_back(maybe_switch)
        m.bump_item(lst)
        m.check(i % 7 or 1)
        if i == at + 2:
            sys.setprofile(None)
    return lst[0]


for round_ in range(2):
    events.clear()
    show(f"profiled {round_}", lambda: profiled(4000, 3000))
    show(f"events {round_}", lambda: events)
