# tier: 3
# features: try_except
# expect: stdout
for kinds in ((ValueError, 42), (42, ValueError)):
    try:
        try: raise ValueError('x')
        except kinds: print('matched')
    except TypeError: print('invalid')
