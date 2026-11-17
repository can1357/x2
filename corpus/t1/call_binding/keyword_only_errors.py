# tier: 1
# features: functions, keyword_only
# expect: stdout
def f(*, x, y=2):
    return x, y

def g(a, *, b):
    return a, b

print(f(x=1), f(y=0, x=1), g(1, b=2))
for call in [lambda: f(1), lambda: f(), lambda: g(1, 2), lambda: g(1), lambda: g(b=2),
             lambda: f(x=1, z=3), lambda: g(1, 2, 3)]:
    try:
        call()
    except TypeError as error:
        print("TypeError:", error)
