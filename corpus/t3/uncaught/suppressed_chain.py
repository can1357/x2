# tier: 3
# features: uncaught, raise_from
# expect: error: RuntimeError
try: raise KeyError('context')
except KeyError: raise RuntimeError('outer') from None
