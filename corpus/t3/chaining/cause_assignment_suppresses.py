# tier: 3
# features: chaining, context
# expect: stdout
e = ValueError()
e.__cause__ = None
print(e.__suppress_context__)
e.__suppress_context__ = False
print(e.__suppress_context__)
