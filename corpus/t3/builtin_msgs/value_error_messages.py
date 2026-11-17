# tier: 3
# features: exceptions, messages
# expect: stdout
cases = [lambda: int("12a"), lambda: [1].index(2), lambda: "abc".index("z"), lambda: (1,).index(5),
         lambda: [].remove(1), lambda: "a,b".split(""), lambda: chr(-1), lambda: range(1, 2, 0),
         lambda: "x".center(5, "ab"), lambda: bytes([256]), lambda: float("x1"), lambda: a, lambda: (lambda: b)()]
for case in cases:
    try:
        case()
    except (ValueError, NameError, TypeError) as error:
        print(type(error).__name__ + ":", error)
x = 1
def f():
    print(x)
    x = 2
try:
    f()
except UnboundLocalError as error:
    print("UnboundLocalError:", error)
