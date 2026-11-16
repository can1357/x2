# tier: 1
# features: functions, return
# expect: stdout
def f():
    return 1, 'two', None
a, b, c = f()
print(f(), a, b, c)
