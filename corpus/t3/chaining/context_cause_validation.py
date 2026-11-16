# tier: 3
# features: chaining, context
# expect: stdout
e = ValueError()
try: e.__cause__ = 'bad'
except TypeError as caught: print(type(caught).__name__)
try: e.__context__ = 42
except TypeError as caught: print(type(caught).__name__)
