# tier: 1
# features: builtins, enumerate, zip, unpacking
# expect: stdout
pairs = list(zip("abc", range(3), [True, False, None]))
print(pairs)
for i, (ch, n, flag) in enumerate(pairs, start=-1):
    print(i, ch, n, flag)
print(list(zip()), list(zip("ab", [])), list(enumerate("", 5)))
print(list(zip("abc", "de", strict=False)))
try:
    list(zip("abc", "de", strict=True))
except ValueError as error:
    print("ValueError:", error)
try:
    list(zip("a", "bc", strict=True))
except ValueError as error:
    print("ValueError:", error)
for a, *rest in zip(range(3), "xyz", "uvw"):
    print(a, rest)
print(list(enumerate(range(2**63 - 1, 2**63 + 1), 2**63)))
