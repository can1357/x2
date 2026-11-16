# tier: 1
# features: functions, evaluation_order, starred
# expect: stdout
def mark(x):
    print('eval', x)
    return x
def f(*a, **kw):
    print(a, kw)
f(x=mark(1), *[mark(2)])
