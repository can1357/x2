# tier: 5
# features: misc_syntax, syntax
# expect: stdout
def f(x): return 0, *x, 9
print(f([]), f([1, 2]))
