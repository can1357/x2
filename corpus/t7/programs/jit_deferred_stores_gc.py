# tier: 7
# features: program, jit, gc, lists
# expect: stdout
# Hot loops that update object state every iteration (a list's length through append, a range
# iterator, an attribute) while allocating, and leave early through break, exceptions and
# exhausted iterators: under `--gc-stress --jit=on` each allocation collects, so a list length
# or iterator field the trace kept only in a register would hide new items from the collector.


class Counter:
    def __init__(self):
        self.value = 0
        self.items = []


def append_pairs(n, stop):
    out = []
    i = 0
    while i < n:
        out.append((i, i + 1))
        if i == stop:
            break
        i += 1
    return out


def append_ranges(n, stop):
    out = []
    for i in range(n):
        out.append([i, -i])
        if i == stop:
            break
    return out


def attribute_and_list(n):
    c = Counter()
    for i in range(n):
        c.value += i
        c.items.append((c.value, str(i)))
    return c


def raising(n, bad):
    out = []
    try:
        for i in range(n):
            out.append({i: i * i})
            if i == bad:
                raise ValueError(i)
    except ValueError as error:
        out.append(("raised", error.args[0]))
    return out


def nested(rows, cols):
    grid = []
    for r in range(rows):
        row = []
        for c in range(cols):
            row.append((r, c, r * c))
        grid.append(row)
    return grid


def checksum(value):
    total = 0
    for item in value:
        if isinstance(item, tuple):
            for part in item:
                total = (total * 31 + (part if isinstance(part, int) else len(str(part)))) % 1000003
        elif isinstance(item, list):
            total = (total * 37 + checksum(item)) % 1000003
        elif isinstance(item, dict):
            for key, inner in item.items():
                total = (total * 41 + key + inner) % 1000003
        else:
            total = (total * 43 + item) % 1000003
    return total


def main():
    for n, stop in ((300, 299), (300, 150), (300, 0), (40, 1000)):
        pairs = append_pairs(n, stop)
        print("pairs", n, stop, len(pairs), pairs[-1], checksum(pairs))
        lists = append_ranges(n, stop)
        print("lists", n, stop, len(lists), lists[-1], checksum(lists))
    c = attribute_and_list(500)
    print("attr", c.value, len(c.items), c.items[-1], checksum(c.items))
    out = raising(300, 177)
    print("raising", len(out), out[-1], checksum(out))
    grid = nested(30, 40)
    print("grid", len(grid), len(grid[-1]), grid[-1][-1], checksum(grid))


main()
