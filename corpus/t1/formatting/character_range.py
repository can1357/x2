# tier: 1
# features: formatting, format
# expect: stdout
try:
    print(format(0x110000, "c"))
except (TypeError, ValueError, OverflowError, ZeroDivisionError, IndexError, KeyError) as e:
    print(type(e).__name__)
