# tier: 3
# features: try_except
# expect: stdout
for cls in (ValueError, TypeError):
    try: raise cls('x')
    except ValueError, TypeError:
        print('matched', cls.__name__)
