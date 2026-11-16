# tier: 6
# features: builtin_functions, builtins, containers, print, list, tuple, dict, sorted, str, len, range, set, frozenset
# expect: stdout
print(list("猫😀"), tuple(range(3)), dict([("a", 1), ("a", 2)]))
print(sorted(set([1, True, 2])), sorted(frozenset([3, 1, 3])))
print(str(123), str(b"abc", "ascii"), len("猫😀"), len(b"abc"))
