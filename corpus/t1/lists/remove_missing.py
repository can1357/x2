# tier: 1
# features: lists, list
# expect: stdout
try:
    print([1].remove(2))
except (TypeError, ValueError, OverflowError, ZeroDivisionError, IndexError, KeyError) as e:
    print(type(e).__name__)
