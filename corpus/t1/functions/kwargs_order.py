# tier: 1
# features: functions, kwargs
# expect: stdout
def f(**kwargs):
    print(list(kwargs.items()))
f(z=1, a=2)
f(**{'b': 3}, c=4, **{'a': 5})
