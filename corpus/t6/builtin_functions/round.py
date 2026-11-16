# tier: 6
# features: builtin_functions, builtins, round, print
# expect: stdout
for x in [0.5, 1.5, 2.5, -0.5, -1.5, 2.675]:
    print(round(x), round(x, 2))
print(round(125, -1), round(135, -1), round(2**100, -5))
