# tier: 6
# features: set_methods, set, frozenset
# expect: stdout
for op in ["or", "and", "sub", "xor"]:
    a = {1, 2}
    alias = a
    b = frozenset([2, 3])
    if op == "or":
        a |= b
    elif op == "and":
        a &= b
    elif op == "sub":
        a -= b
    else:
        a ^= b
    print(op, sorted(a), a is alias)
