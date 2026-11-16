# tier: 1
# features: builtins_core, print
# expect: stdout
print('a', 'b', sep='|', end='!')
print('c', sep=None, end=None)
print()
print('é', '😀', sep='')
