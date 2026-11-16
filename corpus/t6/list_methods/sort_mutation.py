# tier: 6
# features: list_methods, list, sort_mutation
# expect: stdout
x = [3, 1, 2]
def key(v):
    x.append(v)
    return v
try:
    x.sort(key=key)
except ValueError as e:
    print(type(e).__name__)
print(x)
