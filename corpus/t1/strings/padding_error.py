# tier: 1
# features: strings, str
# expect: stdout
try:
    print("a".center(4, "xy"))
except (TypeError, ValueError, OverflowError, ZeroDivisionError, IndexError, KeyError) as e:
    print(type(e).__name__)
