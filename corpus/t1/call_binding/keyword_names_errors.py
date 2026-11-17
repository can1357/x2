# tier: 1
# features: functions, keywords
# expect: stdout
def f(**kw):
    return sorted(kw)

print(f(**{"a b": 1, "": 2}))
d = {"x": 1}
print(f(**d, y=2))
def g(x):
    return x
for call in [lambda: g(**{"x": 1, "y": 2}), lambda: g(1, **{"x": 2}), lambda: g(x=1, **{"x": 2})]:
    try:
        call()
    except TypeError as error:
        print("TypeError:", error)
print(dict(a=1, **{"b": 2}))
try:
    dict(a=1, **{"a": 2})
except TypeError as error:
    print("TypeError:", error)
