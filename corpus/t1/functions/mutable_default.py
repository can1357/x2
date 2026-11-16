# tier: 1
# features: functions, defaults
# expect: stdout
def f(x, values=[]):
    values.append(x)
    print(values)
f(1)
f(2)
f(3, [])
f(4)
