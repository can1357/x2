# tier: 1
# features: control, for, mutation
# expect: stdout
values = [1, 2]
for x in values:
    print(x)
    if x == 1:
        values.append(3)
print(values)
