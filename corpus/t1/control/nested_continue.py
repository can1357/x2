# tier: 1
# features: control, for, continue
# expect: stdout
for i in range(2):
    for j in range(3):
        if j == 1:
            continue
        print(i, j)
    print('outer', i)
