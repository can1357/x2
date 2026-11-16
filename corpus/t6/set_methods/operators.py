# tier: 6
# features: set_methods, set, frozenset
# expect: stdout
for a in [set([1, 2]), frozenset([1, 2])]:
    b = frozenset([2, 3])
    for c in [a | b, a & b, a - b, a ^ b]:
        print(type(c).__name__, sorted(c))
    print(a < b, a <= b, a > b, a >= b, a == b)
    try:
        a | [3]
    except TypeError as e:
        print(type(e).__name__)
