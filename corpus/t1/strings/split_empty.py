# tier: 1
# features: strings, str
# expect: stdout
try:
    print("abc".split(""))
except (TypeError, ValueError, OverflowError, ZeroDivisionError, IndexError, KeyError) as e:
    print(type(e).__name__)
