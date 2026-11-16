# tier: 1
# features: formatting, format
# expect: stdout
try:
    print(format(3, ".2d"))
except (TypeError, ValueError, OverflowError, ZeroDivisionError, IndexError, KeyError) as e:
    print(type(e).__name__)
