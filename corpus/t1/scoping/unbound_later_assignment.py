# tier: 1
# features: scoping, unboundlocalerror
# expect: stdout
x = 9
def f():
    print(x)
    x = 2
try:
    f()
except UnboundLocalError as e:
    print(type(e).__name__)
print(x)
