# tier: 6
# features: builtin_functions, builtins, hash_numbers, print, hash
# expect: stdout
print(hash(0), hash(-1), hash(1), hash(1.0), hash(True) == hash(1))
print(hash(2**100), hash(-2**100))
print(hash(0.5), hash(1+2j))
