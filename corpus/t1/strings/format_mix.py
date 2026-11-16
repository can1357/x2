# tier: 1
# features: strings, str
# expect: stdout
try:
    print("{} {0}".format(1))
except (TypeError, ValueError, OverflowError, ZeroDivisionError, IndexError, KeyError) as e:
    print(type(e).__name__)
