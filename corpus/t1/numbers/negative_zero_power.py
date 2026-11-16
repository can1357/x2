# tier: 1
# features: numbers, int, float
# expect: stdout
try:
    print(0 ** -1)
except (TypeError, ValueError, OverflowError, ZeroDivisionError, IndexError, KeyError) as e:
    print(type(e).__name__)
