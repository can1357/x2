# tier: 3
# features: builtin_errors
# expect: stdout
try: {}['missing']
except Exception as e: print(type(e).__name__)
