# tier: 1
# features: functions, args, starred
# expect: stdout
def f(a, *args):
    print(a, args, type(args).__name__)
f(1)
f(1, 2, 3)
f(*[4, 5])
