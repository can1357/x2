# tier: 1
# features: functions, kwargs
# expect: stdout
def f(a, b, c):
    print(a, b, c)
f(1, c=3, b=2)
f(c=6, a=4, b=5)
