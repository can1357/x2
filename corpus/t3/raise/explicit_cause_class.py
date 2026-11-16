# tier: 3
# features: raise, raise_from
# expect: stdout
try: raise ValueError('outer') from TypeError
except ValueError as e:
    print(type(e.__cause__).__name__, e.__cause__.args)
    print(e.__context__, e.__suppress_context__)
