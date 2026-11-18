# tier: 3
# features: exceptions, jit
# expect: stdout
# `except E as name:` clauses in hot loops reading only `name.args` (raised through two frames):
# an index out of range in the clause, clauses that keep the exception or read its traceback
# or its context.


class Signal(Exception):
    pass


def deepest(value, extra):
    if extra:
        raise Signal(value, extra)
    raise Signal(value)

def middle(value, extra):
    return deepest(value, extra)
def run(n):
    total = 0
    kept = []
    for i in range(n):
        try:
            middle(i % 7, i % 50 == 49)
        except Signal as error:
            total += error.args[0] + len(error.args)
        try:
            middle(i % 5, False)
        except Signal as error:
            try:
                total += error.args[1]
            except IndexError:
                total += 100
        try:
            middle(i, False)
        except Signal as error:
            if i % 400 == 0:
                kept.append(error)
        try:
            middle(i % 3, False)
        except Signal as error:
            depth = 0
            tb = error.__traceback__
            while tb is not None:
                depth += 1
                tb = tb.tb_next
            total += depth
        try:
            try:
                raise KeyError(i)
            except KeyError:
                middle(1, False)
        except Signal as error:
            total += type(error.__context__) is KeyError
    names = [k.args for k in kept]
    return total, names, kept[-1].__traceback__.tb_next.tb_frame.f_code.co_name


print(run(3000))
