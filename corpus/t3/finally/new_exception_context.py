# tier: 3
# features: finally
# expect: stdout
try:
    try: raise ValueError('old')
    finally: raise TypeError('new')
except TypeError as e: print(e.args, e.__context__.args)
