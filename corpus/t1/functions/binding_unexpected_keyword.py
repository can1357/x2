# tier: 1
# features: functions, binding
# expect: stdout
def f(a): pass
try:
    f(1, b=2)
except TypeError as e:
    print(type(e).__name__)
