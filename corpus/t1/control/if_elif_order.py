# tier: 1
# features: control, if
# expect: stdout
def check(x):
    print('check', x)
    return x
if check(0):
    print('bad')
elif check(2):
    print('chosen')
elif check(3):
    print('bad')
else:
    print('bad')
