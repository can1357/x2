# tier: 3
# features: builtin_errors
# expect: stdout
x = 'global'
def f():
    print(x)
    x = 'local'
try: f()
except Exception as e: print(type(e).__name__)
