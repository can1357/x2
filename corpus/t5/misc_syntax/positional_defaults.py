# tier: 5
# features: misc_syntax, syntax
# expect: stdout
def f(a=1, /, b=2, *, c=3): print(a, b, c)
f()
f(4, b=5, c=6)
try: f(a=9)
except TypeError as e: print(type(e).__name__)
