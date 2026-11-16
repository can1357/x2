# tier: 1
# features: numbers, int, bool
# expect: stdout
print(True + True, True * 4, False - True, True / 2)
print(True & False, True | False, True ^ True)
print(type(True & 1).__name__, True & 1, ~1)
