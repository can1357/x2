# tier: 3
# features: try_except
# expect: stdout
def a(): raise KeyError('deep')
def b(): return a()
def c(): return b()
try: c()
except LookupError as e: print(type(e).__name__, e.args)
