# tier: 1
# features: numbers, int, float
# expect: stdout
try:
    print(float(10**1000))
except (TypeError, ValueError, OverflowError, ZeroDivisionError, IndexError, KeyError) as e:
    print(type(e).__name__)
