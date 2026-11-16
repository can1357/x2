# tier: 1
# features: scoping, global
# expect: stdout
x = 1
def f():
    global x
    x += 3
f()
print(x)
