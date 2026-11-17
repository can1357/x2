# tier: 1
# features: functions, errors
# expect: stdout
def f(a, b, c, *, d, e):
    pass

def g(a, b, c=1, d=2):
    pass

for call in [lambda: f(), lambda: f(1), lambda: f(1, 2, 3), lambda: f(1, 2, 3, d=0),
             lambda: g(), lambda: g(1, 2, 3, 4, 5), lambda: g(1, 2, 3, 4, 5, 6)]:
    try:
        call()
    except TypeError as error:
        print("TypeError:", error)
