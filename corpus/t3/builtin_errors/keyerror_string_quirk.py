# tier: 3
# features: builtin_errors
# expect: stdout
for args in ((), ('missing',), (42,), ('a', 'b')):
    e = KeyError(*args)
    print(e.args, str(e), repr(e))
