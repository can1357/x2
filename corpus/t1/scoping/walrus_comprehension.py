# tier: 1
# features: scoping, walrus
# expect: stdout
x = 100
print([x := i * 2 for i in range(3)])
print(x)
def f():
    y = -1
    values = [y := i for i in range(3)]
    return values, y
print(f())
