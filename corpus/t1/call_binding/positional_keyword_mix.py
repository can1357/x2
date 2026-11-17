# tier: 1
# features: functions, keywords, defaults
# expect: stdout
def f(a, b=2, *args, c, d=4, **kw):
    return (a, b, args, c, d, sorted(kw.items()))

print(f(1, c=3))
print(f(1, 5, 6, 7, c=3, e=8))
print(f(a=1, c=3, d=0))
print(f(*[1, 2, 3], **{"c": 9, "z": 0}))
for call in [lambda: f(), lambda: f(1), lambda: f(1, 2, a=3, c=4), lambda: f(c=1)]:
    try:
        call()
    except TypeError as error:
        print("TypeError:", error)
