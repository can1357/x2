# tier: 3
# features: uncaught, context
# expect: error: LookupError
try: raise ValueError('context')
except ValueError: raise LookupError('outer')
