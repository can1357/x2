# tier: 1
# features: lists, list
# expect: stdout
a = [1, 2, 3]
seen = []
for x in a:
    seen.append(x)
    if x == 1:
        a.append(4)
    if x == 2:
        del a[0]
print(seen, a)
