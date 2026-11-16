# tier: 1
# features: dicts, dict
# expect: stdout
try:
    print({} < {})
except (TypeError, ValueError, OverflowError, ZeroDivisionError, IndexError, KeyError) as e:
    print(type(e).__name__)
