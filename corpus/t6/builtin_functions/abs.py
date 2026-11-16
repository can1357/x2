# tier: 6
# features: builtin_functions, builtins, abs, print
# expect: stdout
for x in [0, -2**100, -0.0, -1.5, 3+4j]:
    print(abs(x))
