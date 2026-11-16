# tier: 1
# features: dicts, dict
# expect: stdout
try:
    print(dict([(1, 2, 3)]))
except (TypeError, ValueError, OverflowError, ZeroDivisionError, IndexError, KeyError) as e:
    print(type(e).__name__)
