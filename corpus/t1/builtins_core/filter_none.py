# tier: 1
# features: builtins_core, filter
# expect: stdout
print(list(filter(None, [0, 1, '', 'x', [], [0], None])))
