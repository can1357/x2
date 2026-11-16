# tier: 1
# features: functions, evaluation_order
# expect: stdout
def mark(x):
    print('eval', x)
    return x
def f(*a, **kw):
    print(a, list(kw.items()))
f(mark(1), *[mark(2)], x=mark(3), **{'y': mark(4)})
