# tier: 1
# features: formatting, format, int
# expect: stdout
for n in (0, 31, -31, 2**80):
    print(format(n, "#b"), format(n, "#o"), format(n, "#x"), format(n, "#X"))
