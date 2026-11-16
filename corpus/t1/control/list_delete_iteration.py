# tier: 1
# features: control, for, del
# expect: stdout
values = [0, 1, 2, 3]
for x in values:
    print(x)
    if x == 0:
        del values[0]
print(values)
