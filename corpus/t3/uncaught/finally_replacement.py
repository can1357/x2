# tier: 3
# features: uncaught, finally
# expect: error: TypeError
try: raise ValueError('body')
finally: raise TypeError('cleanup')
