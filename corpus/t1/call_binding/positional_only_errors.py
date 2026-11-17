# tier: 1
# features: functions, positional_only
# expect: stdout
def f(a, b, /, c=3):
    return a, b, c

print(f(1, 2), f(1, 2, 4), f(1, 2, c=5))
for args, kwargs in [((1,), {"b": 2}), ((), {"a": 1, "b": 2}), ((1, 2, 3, 4), {}), ((1, 2), {"d": 1})]:
    try:
        f(*args, **kwargs)
    except TypeError as error:
        print("TypeError:", error)

def g(a, /, **kw):
    return a, kw
print(g(1, a=2))
