# tier: 3
# features: chaining, context
# expect: stdout
e = ValueError('x')
print(e.__cause__, e.__context__, e.__suppress_context__, e.__traceback__)
