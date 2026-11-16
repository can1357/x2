# tier: 1
# features: formatting, format
# expect: stdout
try:
    print(format(1.2, "q"))
except (TypeError, ValueError, OverflowError, ZeroDivisionError, IndexError, KeyError) as e:
    print(type(e).__name__)
