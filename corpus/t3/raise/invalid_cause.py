# tier: 3
# features: raise, raise_from
# expect: stdout
try: raise ValueError('x') from 42
except TypeError as e: print(type(e).__name__)
