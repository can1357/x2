# tier: 1
# features: functions, varargs
# expect: stdout
def f(*args, **kwargs):
    return args, kwargs

t = (1, 2)
args, kwargs = f(*t)
print(args == t, type(args).__name__, kwargs)
d = {"a": 1}
_, kw = f(**d)
kw["b"] = 2
print(d, kw)
print(f(*[], **{}), f(*(), *(1,), **{"x": 0}))
def g(a, *args, a2=None):
    return a, args, a2
print(g(*range(4)), g(1, a2=2))
try:
    g(a=1, *[2])
except TypeError as error:
    print("TypeError:", error)
