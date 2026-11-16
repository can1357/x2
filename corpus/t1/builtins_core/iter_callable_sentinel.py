# tier: 1
# features: builtins_core, iter
# expect: stdout
values = [1, 2, 0, 3]
def take():
    return values.pop(0)
print(list(iter(take, 0)))
print(values)
