# tier: 6
# features: functools
# expect: stdout
from functools import cmp_to_key
def cmp(a, b):
    return (len(a) > len(b)) - (len(a) < len(b))
print(sorted(['zz', '', 'a', 'bb', 'c'], key=cmp_to_key(cmp)))
k = cmp_to_key(cmp)
print(k('a') == k('b'), k('') < k('x'))
