# tier: 1
# features: strings, str
# expect: stdout
print(repr("é".center(6, "-")), repr("é".ljust(4, ".")), repr("é".rjust(4, ".")))
print("-12".zfill(6), "+12".zfill(6), "123".zfill(2))
