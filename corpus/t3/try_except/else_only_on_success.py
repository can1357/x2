# tier: 3
# features: try_except
# expect: stdout
for fail in (False, True):
    try:
        print('try', fail)
        if fail: raise ValueError
    except ValueError:
        print('caught')
    else:
        print('else')
