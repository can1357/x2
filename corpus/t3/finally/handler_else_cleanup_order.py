# tier: 3
# features: finally
# expect: stdout
for fail in (False, True):
    try:
        if fail: raise ValueError
        print('body')
    except ValueError: print('handler')
    else: print('else')
    finally: print('cleanup')
