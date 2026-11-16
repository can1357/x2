# tier: 1
# features: builtins_core, sorted
# expect: stdout
def key(x):
    print('key', x)
    return -x
print(sorted([2, 1, 3], key=key))
