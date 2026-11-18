# tier: 7
# features: jit, exceptions, traceback
# expect: stdout

# A raise through frames a trace inlined, into a handler of the loop frame that keeps the
# exception: one traceback entry per frame, each frame's locals as they were when the
# exception left it, line numbers, and the implicit context.
class Signal(Exception):
    pass


def deepest(value, scale):
    doubled = value * scale
    raise Signal(doubled)


def middle(value):
    offset = value + 1
    return deepest(offset, 2)


def outer(value):
    return middle(value)


def describe(error):
    rows = []
    tb = error.__traceback__
    while tb is not None:
        frame = tb.tb_frame
        local_values = sorted((name, value) for name, value in frame.f_locals.items()
                              if isinstance(value, int))
        rows.append((frame.f_code.co_name, tb.tb_lineno, local_values))
        tb = tb.tb_next
    return rows, repr(error.__context__)


def run(count, context):
    total = 0
    last = None
    for i in range(count):
        try:
            if context:
                try:
                    {}[i % 3]
                except KeyError:
                    outer(i % 7)
            else:
                outer(i % 7)
        except Signal as error:
            total += error.args[0]
            last = error
    return total, describe(last)


print(run(3000, False))
print(run(3000, True))
