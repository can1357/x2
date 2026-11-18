# tier: 7
# features: program, jit, invalidation, functions, threads
# expect: stdout
# Functions inlined into hot loops change while the loops run: `__code__`, `__defaults__` and
# `__kwdefaults__` assigned from the loop body, from a callee the loop calls, and from another
# thread the loop starts and joins. Every iteration after a change must see it (a trace that
# relied on the old function is invalidated, or its guards after the call catch the change).
import threading


def f(x):
    return x + 1


def f_alt(x):
    return x * 3


def g(x, by=1):
    return x + by


def h(x, *, k=2):
    return x * k


def swap_code():
    f.__code__ = f_alt.__code__


def new_defaults():
    g.__defaults__ = (10,)


def new_kwdefaults():
    h.__kwdefaults__ = {"k": 5}


def in_body(n):
    t = 0
    for i in range(n):
        t += f(i) + g(i) + h(i)
        if i == n // 3:
            f.__code__ = f_alt.__code__
        if i == n // 2:
            g.__defaults__ = (7,)
            h.__kwdefaults__ = {"k": 3}
    return t


def from_callee(n):
    t = 0
    for i in range(n):
        t += f(i) + g(i) + h(i)
        if i == n // 3:
            swap_code()
        if i == n // 2:
            new_defaults()
            new_kwdefaults()
    return t


def from_thread(n):
    t = 0
    for i in range(n):
        t += f(i) + g(i) + h(i)
        if i == n // 2:
            worker = threading.Thread(target=lambda: (swap_code(), new_defaults(), new_kwdefaults()))
            worker.start()
            worker.join()
    return t


def reset():
    f.__code__ = reset_code
    g.__defaults__ = (1,)
    h.__kwdefaults__ = {"k": 2}


reset_code = f.__code__
for run in (in_body, from_callee, from_thread):
    reset()
    print(run.__name__, run(3000))
