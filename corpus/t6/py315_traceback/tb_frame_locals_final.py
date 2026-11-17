# tier: 6
# features: traceback, frame, locals, generators
# expect: stdout
# Frames keep their final locals; generator frames; clear() and traceback.clear_frames().
import traceback


def catcher():
    a = 1
    try:
        1 / 0
    except ZeroDivisionError as e:
        tb = e.__traceback__
    a = 2
    b = 3
    return tb


tb = catcher()
fr = tb.tb_frame
print(list(fr.f_locals), fr.f_locals["a"], fr.f_lineno, tb.tb_lineno)
fr.f_locals["a"] = 40
fr.f_locals["extra"] = 5
print(fr.f_locals["a"], fr.f_locals["extra"], len(fr.f_locals))
fr.clear()
print(dict(fr.f_locals))


def gen(n):
    v = n
    yield v
    w = v * 2
    raise KeyError(w)


g = gen(3)
next(g)
try:
    next(g)
except KeyError as e:
    gf = e.__traceback__.tb_next.tb_frame
    print(gf.f_code.co_name, dict(gf.f_locals), gf.f_lineno, gf.f_back, g.gi_frame)


def deep(k):
    s = "x" * k
    raise ValueError(s)

def mid(j):
    return deep(j + 1)


try:
    mid(2)
except ValueError as e:
    traceback.clear_frames(e.__traceback__)
    t = e.__traceback__.tb_next
    while t:
        print(t.tb_frame.f_code.co_name, dict(t.tb_frame.f_locals))
        t = t.tb_next
