# tier: 7
# features: program, jit, iterators
# expect: stdout
# `for a, b in enumerate(...)` / `zip(...)` loops whose row the interpreter may write
# straight into the body's UNPACK (fusion). A trace recorded before the interpreter decided
# the fusion (tiny hot counts, `--jit-stress`) must leave the same state either way: the
# loop variables advance every iteration, also when the item register is itself one of the
# unpacking targets.


class Named(int):
    def __new__(cls, value, name):
        self = super().__new__(cls, value)
        self.name = name
        return self


def make(names):
    return [Named(i, name) for i, name in enumerate(names)]


def zipped(xs, ys):
    total = 0
    for a, b in zip(xs, ys):
        total += a * b
    return total


def reuse(rows):
    out = []
    for row in rows:
        for k, row in enumerate(row):
            out.append((k, row))
    return out


items = make(["N%d" % i for i in range(80)])
print([item.name for item in items][10:14], sum(items))
print(zipped(list(range(100)), list(range(1, 90))))
print(len(reuse([list(range(5))] * 40)), reuse([list(range(5))] * 40)[-3:])
codes = {item.name: item for item in items}
print(len(codes), codes["N42"], codes["N79"].name)
