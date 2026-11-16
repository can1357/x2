# tier: 1
# features: functions, positional_only, kwargs
# expect: stdout
def f(name, /, **kw):
    print(name, kw)
f(1, name=2)
f(3)
