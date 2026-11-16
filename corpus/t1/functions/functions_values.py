# tier: 1
# features: functions, lambda
# expect: stdout
def inc(x):
    return x + 1
def apply(f, x):
    return f(x)
f = inc
print(apply(f, 4))
print([g(2) for g in [inc, lambda x: x * 3]])
