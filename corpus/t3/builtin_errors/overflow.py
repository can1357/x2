# tier: 3
# features: builtin_errors
# expect: stdout
try: float(10 ** 1000)
except Exception as e: print(type(e).__name__)
