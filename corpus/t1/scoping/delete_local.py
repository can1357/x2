# tier: 1
# features: scoping, del
# expect: stdout
x = 7
def f():
    x = 2
    del x
    try:
        print(x)
    except UnboundLocalError as e:
        print(type(e).__name__)
f()
print(x)
