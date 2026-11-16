# tier: 3
# features: raise, raise_from
# expect: stdout
cause = KeyError('cause')
try: raise ValueError('outer') from cause
except ValueError as e: print(e.__cause__ is cause, e.__suppress_context__)
