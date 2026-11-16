# tier: 5
# features: misc_syntax, syntax
# expect: stdout
def f():
 yield 0, *[1, 2], 3
print(list(f()))
