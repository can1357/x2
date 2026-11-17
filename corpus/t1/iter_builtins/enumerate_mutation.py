# tier: 1
# features: enumerate, mutation
# expect: stdout
items = ["a", "b", "c"]
for i, item in enumerate(items):
    if item == "a":
        items.append("d")
    print(i, item)
for i, item in enumerate(items):
    if i == 0:
        del items[0]
    print(i, item)
print(items)
pairs = dict(enumerate("xyz", 1))
print(pairs)
for idx, (key, value) in enumerate(sorted(pairs.items(), reverse=True)):
    print(idx, key, value)
