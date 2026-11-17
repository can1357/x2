# tier: 7
# features: program, jit, calls, keywords, errors
# expect: stdout
# Binding errors of calls the JIT inlines with their arguments bound at recording: the loop
# is traced with a call that binds, then a later iteration's call must raise the binder's
# error (unexpected or repeated keyword, missing argument, too many positionals) exactly as
# the interpreter does, from a changed callee, `**` pack, `*` pack or `__kwdefaults__`.

def f(a, b=2, *, c=3):
    return a + b + c

def g(a):
    return a

def h(a, *, c):
    return a + c

GOOD_C = {'c': 1}
GOOD_B = {'b': 1}
EMPTY = {}
REPEATED = {'a': 1}
UNKNOWN = {'z': 1}

def run(label, step, n=3000):
    t = 0
    try:
        for i in range(n):
            t += step(i, i == n - 1)
    except TypeError as e:
        print(label, t, e)
    else:
        print(label, t, 'no error')

run('callee', lambda i, last: (g if last else f)(i, c=1))
run('repeated', lambda i, last: f(i, **(REPEATED if last else GOOD_C)))
run('unexpected', lambda i, last: f(i, **(UNKNOWN if last else GOOD_B)))
run('missing', lambda i, last: h(i, **(EMPTY if last else GOOD_C)))
run('positional', lambda i, last: f(*((i, 1, 2) if last else (i, 1))))
run('star-extra', lambda i, last: g(*([i, 2] if last else [i])))

def kwdefaults_removed(n=3000):
    t = 0
    try:
        for i in range(n):
            if i == n - 1:
                del f.__kwdefaults__['c']
            t += f(i)
    except TypeError as e:
        print('kwdefaults', t, e)
    f.__kwdefaults__ = {'c': 3}

kwdefaults_removed()

class C:
    def m(self, a, *, k):
        return a + k

def method_errors(n=3000):
    m = C().m
    t = 0
    try:
        for i in range(n):
            t += m(i, k=1) if i < n - 1 else m(i, j=1)
    except TypeError as e:
        print('method', t, e)

method_errors()
