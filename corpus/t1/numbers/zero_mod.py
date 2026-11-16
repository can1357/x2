# tier: 1
# features: numbers, int, float
# expect: stdout
try:
    print(1.0 % 0.0)
except (TypeError, ValueError, OverflowError, ZeroDivisionError, IndexError, KeyError) as e:
    print(type(e).__name__)
