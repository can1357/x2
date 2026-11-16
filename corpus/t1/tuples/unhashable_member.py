# tier: 1
# features: tuples, tuple
# expect: stdout
try:
    print(hash((1, [])) == 0)
except TypeError as e:
    print(type(e).__name__)
