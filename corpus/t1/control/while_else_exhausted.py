# tier: 1
# features: control, while, continue
# expect: stdout
x = 3
while x:
    x -= 1
    if x == 1:
        continue
    print(x)
else:
    print('done', x)
