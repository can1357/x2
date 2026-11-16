# tier: 1
# features: lists, list
# expect: stdout
a = ["bbb", "a", "cc", "d"]
print(a.sort(key=len), a)
print(sorted(a, key=len, reverse=True), a)
