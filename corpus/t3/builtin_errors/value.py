# tier: 3
# features: builtin_errors
# expect: stdout
try: int('no')
except Exception as e: print(type(e).__name__)
