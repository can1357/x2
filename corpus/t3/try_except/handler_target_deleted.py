# tier: 3
# features: try_except
# expect: stdout
e = 'before'
try: raise ValueError('x')
except ValueError as e: print(type(e).__name__)
try: print(e)
except NameError as exc: print(type(exc).__name__)
