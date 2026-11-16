# tier: 1
# features: control, for, continue
# expect: stdout
for x in range(3):
    if x < 2:
        continue
    print(x)
else:
    print('done', x)
