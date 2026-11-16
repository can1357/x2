# tier: 6
# features: str_methods, str, expandtabs
# expect: stdout
for n in [0, 1, 4, -1]:
    print(repr("a\tb\n\tc\r\td".expandtabs(n)))
