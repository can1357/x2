# tier: 4
# features: generators, exceptions, jit
# expect: stdout
# A callee with a loop of its own called from a recorded generator body raises: the exit
# finds the generator frame running and the traceback names it.
def bad(i):
    for k in range(3):
        if i == 777 and k == 2:
            raise ValueError(i)
    return i
def raiser(n):
    for i in range(n):
        yield bad(i)
try:
    print(sum(raiser(1000)))
except ValueError as e:
    tb = e.__traceback__
    names = []
    while tb:
        names.append(tb.tb_frame.f_code.co_name)
        tb = tb.tb_next
    print('ValueError', e, names)
