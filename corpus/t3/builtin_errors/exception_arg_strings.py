# tier: 3
# features: builtin_errors
# expect: stdout
for args in ((), ('x',), ('x', 2)):
    e = ValueError(*args)
    print(e.args, str(e), repr(e))
