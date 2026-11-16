# tier: 3
# features: raise, raise_from
# expect: stdout
try:
    try: raise KeyError('hidden')
    except KeyError: raise ValueError('shown') from None
except ValueError as e:
    print(e.__cause__, type(e.__context__).__name__, e.__suppress_context__)
