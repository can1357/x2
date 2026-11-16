# tier: 3
# features: finally
# expect: stdout
try:
    try: raise ValueError('active')
    finally:
        print('cleanup')
        raise
except ValueError as e: print(e.args)
