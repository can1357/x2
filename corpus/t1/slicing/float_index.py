# tier: 1
# features: slicing, slice, list
# expect: stdout
try:
    print([1, 2][1.0:])
except (TypeError, ValueError, OverflowError, ZeroDivisionError, IndexError, KeyError) as e:
    print(type(e).__name__)
