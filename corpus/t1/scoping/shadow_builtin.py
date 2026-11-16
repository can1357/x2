# tier: 1
# features: scoping, builtins
# expect: stdout
def f(len):
    print(len)
f(4)
print(len([1, 2]))
