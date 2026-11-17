# tier: 3
# features: raise
# expect: stdout
import traceback


class Signal(Exception):
    pass


def deepest(value):
    raise Signal(value)


def middle(value):
    return deepest(value)


def outer(value):
    return middle(value)


def run(n):
    total = 0
    shapes = set()
    for i in range(n):
        try:
            outer(i % 7)
        except Signal as error:
            total += error.args[0]
            frames = traceback.extract_tb(error.__traceback__)
            shapes.add(tuple((frame.name, frame.lineno, frame.line) for frame in frames))
            if error.__context__ is not None:
                shapes.add(("context", type(error.__context__).__name__))
    return total, shapes


for n in (5, 3000):
    total, shapes = run(n)
    print(n, total)
    for shape in sorted(shapes, key=repr):
        print(" ", shape)


def chained(n):
    seen = set()
    for i in range(n):
        try:
            try:
                {}[i]
            except KeyError:
                outer(i)
        except Signal as error:
            context = error.__context__
            seen.add((type(context).__name__, context.args[0] == i,
                      len(traceback.extract_tb(error.__traceback__))))
    return sorted(seen)


print(chained(3000))
