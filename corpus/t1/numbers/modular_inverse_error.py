# tier: 1
# features: numbers, int, float
# expect: stdout
try:
    print(pow(2, -1, 4))
except (TypeError, ValueError, OverflowError, ZeroDivisionError, IndexError, KeyError) as e:
    print(type(e).__name__)
