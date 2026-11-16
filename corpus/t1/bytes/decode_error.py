# tier: 1
# features: bytes, bytes
# expect: stdout
try:
    b"\xff".decode("utf-8")
except UnicodeDecodeError as e:
    print(type(e).__name__)
