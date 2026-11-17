# tier: 1
# features: functions, lambda
# expect: stdout
cases = [
    (lambda: 0, ()),
    (lambda *a: a, (1, 2)),
    (lambda a, /, b=2, *c, d=4, **e: (a, b, c, d, e), (1,)),
    (lambda a=lambda: 1: a(), ()),
]
for fn, args in cases:
    print(fn(*args), fn.__name__, fn.__code__.co_argcount, fn.__code__.co_kwonlyargcount)
try:
    (lambda x: x)()
except TypeError as error:
    print("TypeError:", error)
try:
    (lambda: 0)(1)
except TypeError as error:
    print("TypeError:", error)
