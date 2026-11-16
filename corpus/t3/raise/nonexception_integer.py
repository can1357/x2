# tier: 3
# features: raise
# expect: stdout
try: raise 42
except TypeError as e: print(type(e).__name__)
