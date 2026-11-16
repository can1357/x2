# tier: 1
# features: scoping, global
# expect: stdout
x = 'global'
def f():
    x = 'local'
    print(x)
f()
print(x)
