# tier: 3
# features: raise
# expect: stdout
try: raise None
except TypeError as e: print(type(e).__name__)
