# tier: 1
# features: control, while
# expect: stdout
x = 0
while x:
    print('bad')
else:
    print('empty', x)
