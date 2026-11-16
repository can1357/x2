# tier: 3
# features: raise
# expect: stdout
e = ValueError('old')
e.args = ['new', 2]
print(e.args, str(e), repr(e))
e.args = ()
print(e.args, str(e), repr(e))
