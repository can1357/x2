# tier: 6
# features: traceback, frame, locals, jit
# expect: stdout
# Locals of frames an exception leaves, raised over and over from a hot loop.


class Signal(Exception):
    pass


def leaf(v):
    w = v * 3
    if v % 5 == 4:
        raise Signal(w)
    return w


def middle(u):
    t = u + 1
    return leaf(t)


def run(n):
    total = 0
    seen = []
    for i in range(n):
        try:
            total += middle(i)
        except Signal as e:
            tb = e.__traceback__
            row = []
            while tb is not None:
                f = tb.tb_frame
                row.append((f.f_code.co_name, sorted(k for k in f.f_locals if k != "seen")))
                if f.f_code.co_name != "run":
                    total += sum(f.f_locals.values())
                tb = tb.tb_next
            if not seen or seen[-1] != row:
                seen.append(row)
        try:
            {}[i]
        except KeyError as e:
            total += e.__traceback__.tb_frame.f_locals["i"]
    return total, seen


total, seen = run(3000)
print(total)
for row in seen:
    print(row)

