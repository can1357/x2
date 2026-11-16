# tier: 5
# features: misc_syntax, syntax
# expect: stdout
def f(x, /, **kw): print(x, kw)
f(1, x=2)
try: f(x=1)
except TypeError as e: print(type(e).__name__)
