# tier: 3
# features: try_except
# expect: stdout
original = ValueError('x')
try:
    try: raise original
    except ValueError: raise
except ValueError as e: print(e is original)
