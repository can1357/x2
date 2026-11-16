# tier: 3
# features: uncaught, raise_from
# expect: error: TypeError
try: raise KeyError('cause')
except KeyError as e: raise TypeError('outer') from e
