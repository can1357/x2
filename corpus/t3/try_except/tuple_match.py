# tier: 3
# features: try_except
# expect: stdout
for cls in (ValueError, TypeError, LookupError):
    try:
        raise cls('x')
    except (ValueError, TypeError) as e:
        print('tuple', type(e).__name__)
    except Exception as e:
        print('other', type(e).__name__)
