# tier: 3
# features: raise
# expect: stdout
try: raise 'bad'
except TypeError as e: print(type(e).__name__)
