# tier: 6
# features: traceback, frame, locals
# expect: stdout
# A traceback keeps each frame's locals: arguments, *args/**kwargs, cells, free variables.
import inspect
import sys


def h(n, *a, k=1, **kw):
    z = n + 1
    return {}[n]


def outer(p, q):
    x = 10
    r = [p]

    def inner(m):
        y = x + m
        return h(y, p)

    return inner(q), r


try:
    h(3, 4, k=2, q=5)
except KeyError as e:
    f = e.__traceback__.tb_next.tb_frame
    print(f.f_code.co_name, dict(f.f_locals))
    info = inspect.getargvalues(f)
    print(info)
    print(inspect.formatargvalues(*info))
    print(f.f_back is sys._getframe(), f.f_lineno)

try:
    outer(1, 2)
except KeyError as e:
    tb = e.__traceback__.tb_next
    names = []
    while tb is not None:
        frame = tb.tb_frame
        names.append(frame.f_code.co_name)
        shown = [(k, "<fn>" if callable(v) else v) for k, v in frame.f_locals.items()]
        print(frame.f_code.co_name, shown)
        print(" back:", frame.f_back.f_code.co_name, frame.f_back is tb_prev if names[1:] else "-")
        tb_prev = frame
        tb = tb.tb_next
    print(names)

# A frame object taken while running is the traceback's frame.
def taken():
    me = sys._getframe()
    v = 7
    raise ValueError(v)

try:
    taken()
except ValueError as e:
    fr = e.__traceback__.tb_next.tb_frame
    print(fr.f_locals["me"] is fr, sorted(fr.f_locals))
