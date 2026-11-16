# tier: 1
# features: control, range
# expect: stdout
try:
    print(list(range(1, 4, -2)))
except ValueError as e:
    print(type(e).__name__)
