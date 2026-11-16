# tier: 3
# features: try_except
# expect: stdout
try:
    raise ValueError('outer')
except ValueError as outer:
    try:
        try: raise TypeError('inner')
        except TypeError: print('inner handled')
        raise
    except ValueError as again:
        print(again is outer, again.args)
