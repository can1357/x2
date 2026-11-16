# tier: 1
# features: control, for, break
# expect: stdout
for i in range(3):
    for j in range(3):
        if j == i:
            break
        print(i, j)
    else:
        print('bad')
else:
    print('outer', i, j)
