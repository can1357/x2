# tier: 6
# features: list_methods, list, reverse
# expect: stdout
for x in [[], [1], [1, 2, 3, 4]]:
    print(x.reverse(), x)
