# tier: 1
# features: bytes, bytes
# expect: stdout
try:
    print(bytes([256]))
except (TypeError, ValueError, OverflowError, ZeroDivisionError, IndexError, KeyError) as e:
    print(type(e).__name__)
