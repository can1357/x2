# tier: 3
# features: builtin_errors
# expect: stdout
try: missing_variable
except Exception as e: print(type(e).__name__)
