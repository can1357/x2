# tier: 1
# features: functions, defaults, attributes
# expect: stdout
def f(x=1, *, y=2):
    print(x, y)
f()
f.__defaults__ = (7,)
f.__kwdefaults__ = {'y': 8}
f()
f(3, y=4)
