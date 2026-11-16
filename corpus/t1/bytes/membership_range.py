# tier: 1
# features: bytes, bytes
# expect: stdout
try:
    print(256 in b"abc")
except (TypeError, ValueError, OverflowError, ZeroDivisionError, IndexError, KeyError) as e:
    print(type(e).__name__)
