# tier: 1
# features: functions, binding
# expect: stdout
def f(**kw): pass
try:
    f(**{'a': 1}, **{'a': 2})
except TypeError as e:
    print(type(e).__name__)
