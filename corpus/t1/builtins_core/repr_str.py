# tier: 1
# features: builtins_core, repr
# expect: stdout
print(repr('a\nb\t"é😀'))
print(str(None), repr([1, 'x']))
print(str(), repr(''))
