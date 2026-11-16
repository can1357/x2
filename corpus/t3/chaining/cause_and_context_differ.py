# tier: 3
# features: chaining, raise_from, context
# expect: stdout
cause = TypeError('cause')
try:
    try: raise KeyError('context')
    except KeyError: raise ValueError('new') from cause
except ValueError as e:
    print(type(e.__cause__).__name__, type(e.__context__).__name__)
    print(e.__suppress_context__)
