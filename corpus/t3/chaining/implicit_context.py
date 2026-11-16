# tier: 3
# features: chaining, context
# expect: stdout
try:
    try: raise KeyError('old')
    except KeyError: raise ValueError('new')
except ValueError as e:
    print(type(e.__context__).__name__, e.__cause__, e.__suppress_context__)
