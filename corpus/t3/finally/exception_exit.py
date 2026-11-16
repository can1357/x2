# tier: 3
# features: finally
# expect: stdout
try:
    try: raise ValueError('x')
    finally: print('cleanup')
except ValueError as e: print(e.args)
