# tier: 4
# features: generators, exceptions, jit
# expect: stdout
# Helpers raising inside inlined generator bodies themselves (ADR 0117 slice 3): list.pop and
# str.split raising in the body, caught by the consumer's loop, by next(), through yield from,
# with the traceback's frames and the generators' state afterwards.
import sys
def popper(stack, n):
    for i in range(n):
        yield stack.pop() + i
def splitter(words, seps):
    for w, s in zip(words, seps):
        yield len(w.split(s))
def nested_pop(stacks, n):
    for stack in stacks:
        yield from popper(stack, n)
def drive(n):
    out = []
    t = 0
    for k in range(40):
        try:
            for v in popper(list(range(n // 2)), n):
                t += v
        except IndexError:
            t += 1000
    out.append(t)
    g = popper(list(range(n)), n + 1)
    t = 0
    try:
        while True:
            t += next(g)
    except IndexError as e:
        out.append((t, str(e), g.gi_frame is None))
    try:
        out.append(sum(splitter(['a b c'] * n, [' '] * (n - 1) + [''])))
    except ValueError as e:
        out.append(str(e))
    t = 0
    try:
        for v in nested_pop([list(range(n)) for _ in range(5)] + [[]], 3):
            t += v
    except IndexError as e:
        out.append((t, str(e)))
    return out
for n in (5, 60, 300, 1000):
    print(n, drive(n))
def tb_pop():
    g = popper(list(range(100)), 300)
    try:
        for _ in g:
            pass
    except IndexError:
        tb = sys.exc_info()[2]
        frames = []
        while tb is not None:
            frames.append((tb.tb_frame.f_code.co_name, tb.tb_lineno))
            tb = tb.tb_next
        return frames, g.gi_frame is None
print(tb_pop())
