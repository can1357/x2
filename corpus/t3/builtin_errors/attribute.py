# tier: 3
# features: builtin_errors
# expect: stdout
try: (1).missing
except Exception as e: print(type(e).__name__)
