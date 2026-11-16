# tier: 1
# features: functions, starred, kwargs
# expect: stdout
def f(*a, **kw):
    print(a, list(kw.items()))
f(0, *[1, 2], 3, *(), *[4], x=5, **{'y': 6})
