# tier: 1
# features: functions, lambda, defaults
# expect: stdout
x = 2
f = lambda a=x, *, b=3: a + b
x = 9
print(f(), f(4, b=5))
