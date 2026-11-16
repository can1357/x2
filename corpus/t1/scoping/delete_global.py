# tier: 1
# features: scoping, del, global
# expect: stdout
x = 4
def f():
    global x
    del x
f()
try:
    print(x)
except NameError as e:
    print(type(e).__name__)
