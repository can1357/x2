# tier: 1
# features: scoping, global
# expect: stdout
def f():
    return x
x = 1
print(f())
x = 5
print(f())
