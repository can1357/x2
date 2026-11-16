# tier: 1
# features: control, for
# expect: stdout
x = 'before'
for x in []:
    print('bad')
else:
    print('empty', x)
