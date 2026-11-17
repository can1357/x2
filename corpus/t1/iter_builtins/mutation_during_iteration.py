# tier: 1
# features: lists, dicts, iteration, mutation
# expect: stdout
data = [1, 2, 3]
for x in data:
    if x < 3:
        data.append(x + 10)
print(data)
data = [1, 2, 3, 4]
for x in data:
    data.remove(x)
print(data)
d = {1: 1, 2: 2}
try:
    for k in d:
        d[k + 10] = 0
except RuntimeError as error:
    print("RuntimeError:", error)
d = {1: 1}
for k in d:
    d[k] = 5
print(d)
s = {1, 2}
try:
    for x in sorted(s) + [0]:
        s.add(x + 100)
        if x == 0:
            print(len(s), sum(s))
except RuntimeError as error:
    print("RuntimeError:", error)
it = iter(data)
data.extend([7, 8])
print(list(it))
