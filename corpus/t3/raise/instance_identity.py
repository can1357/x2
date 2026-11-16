# tier: 3
# features: raise
# expect: stdout
e = ValueError('x')
try: raise e
except ValueError as caught: print(caught is e, caught.args)
