# tier: 1
# features: functions, keyword_only
# expect: stdout
def f(a, *, b, c=3):
    print(a, b, c)
f(1, b=2)
f(c=6, b=5, a=4)
