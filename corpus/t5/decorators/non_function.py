# tier: 5
# features: decorators, decoration_order
# expect: stdout
def deco(fn): return {'name': fn.__name__, 'value': fn()}
@deco
def f(): return 42
print(type(f).__name__, f)
