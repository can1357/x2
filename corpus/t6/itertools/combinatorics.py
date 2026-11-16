# tier: 6
# features: itertools
# expect: stdout
from itertools import product, permutations, combinations, combinations_with_replacement
for f in [permutations, combinations, combinations_with_replacement]:
    print(f.__name__, list(f('ab', 0)), list(f('ab', 2)), list(f('', 1)))
print(list(product('ab', repeat=2)))
print(list(product()), list(product([], [1])))
print(list(permutations('ab', 3)))
