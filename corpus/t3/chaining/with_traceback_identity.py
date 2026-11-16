# tier: 3
# features: chaining
# expect: stdout
e = ValueError('x')
try: raise e
except ValueError as caught: tb = caught.__traceback__
other = TypeError('y')
print(other.with_traceback(tb) is other, other.__traceback__ is tb)
print(other.with_traceback(None) is other, other.__traceback__ is None)
