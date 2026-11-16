# tier: 3
# features: raise
# expect: stdout
try: raise ValueError
except ValueError as e: print(type(e).__name__, e.args)
