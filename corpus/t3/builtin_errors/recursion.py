# tier: 3
# features: builtin_errors
# expect: stdout
def f(): return f()
try: f()
except RecursionError as e: print(type(e).__name__, isinstance(e, RuntimeError))
