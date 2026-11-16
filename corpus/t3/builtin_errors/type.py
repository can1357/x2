# tier: 3
# features: builtin_errors
# expect: stdout
try: 1 + 'x'
except Exception as e: print(type(e).__name__)
