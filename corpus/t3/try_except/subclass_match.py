# tier: 3
# features: try_except
# expect: stdout
class Child(ValueError): pass
try:
    raise Child('child')
except ValueError as e:
    print(type(e).__name__, e.args)
