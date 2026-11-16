# tier: 1
# features: builtins_core, any
# expect: stdout
print(any([]), all([]))
print(any([0, [], 3]), all([1, 'x', []]))
