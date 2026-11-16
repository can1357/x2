# tier: 1
# features: scoping, unboundlocalerror
# expect: stdout
x = 9
def f():
    x += 1
try:
    f()
except UnboundLocalError as e:
    print(type(e).__name__)
