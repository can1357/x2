# tier: 1
# features: functions, binding
# expect: stdout
def f(*a): pass
try:
    f(*3)
except TypeError as e:
    print(type(e).__name__)
