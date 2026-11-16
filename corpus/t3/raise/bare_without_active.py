# tier: 3
# features: raise
# expect: stdout
try: raise
except RuntimeError as e: print(type(e).__name__)
