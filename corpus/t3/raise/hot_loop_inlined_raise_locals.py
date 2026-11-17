# tier: 3
# features: raise
# expect: stdout
class Signal(Exception):
    pass


def deepest(value, scale):
    doubled = value * scale
    raise Signal(doubled)


def middle(value):
    label = "m%d" % value
    return deepest(value, 2)


def outer(value):
    unused = None
    return middle(value + 1)


def frames_of(error):
    rows = []
    tb = error.__traceback__
    while tb is not None:
        frame = tb.tb_frame
        back = frame.f_back.f_code.co_name if frame.f_back is not None else None
        local = frame.f_locals
        shown = sorted(local) if frame.f_code.co_name == "run" else sorted(local.items())
        rows.append((frame.f_code.co_name, tb.tb_lineno, frame.f_lineno, back, shown))
        tb = tb.tb_next
    return rows


def run(n):
    total = 0
    last = None
    seen = set()
    for i in range(n):
        try:
            outer(i % 5)
        except Signal as error:
            total += error.args[0]
            rows = frames_of(error)
            seen.add(repr([row[:4] for row in rows]))
            last = rows
    return total, sorted(seen), last


for n in (3, 2000):
    total, shapes, last = run(n)
    print(n, total, shapes)
    for row in last:
        print(" ", *row)
