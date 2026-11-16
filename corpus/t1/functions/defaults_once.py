# tier: 1
# features: functions, defaults
# expect: stdout
def mark(x):
    print('default', x)
    return x
def f(a=mark(1), b=mark(2)):
    print(a, b)
f()
f(9)
f()
