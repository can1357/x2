# tier: 5
# features: decorators, decoration_order
# expect: stdout
def deco(fn):
 def wrapped(*args): return fn(*args)
 wrapped.__name__ = fn.__name__
 wrapped.__doc__ = fn.__doc__
 return wrapped
@deco
def named(x):
 'documentation'
 return x + 1
print(named.__name__, named.__doc__, named(2))
