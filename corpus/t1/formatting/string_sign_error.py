# tier: 1
# features: formatting, format
# expect: stdout
try:
    print(format("a", "+s"))
except (TypeError, ValueError, OverflowError, ZeroDivisionError, IndexError, KeyError) as e:
    print(type(e).__name__)
