# tier: 1
# features: sets, set
# expect: stdout
try:
    value = {1} | [2]
    print(sorted(value))
except TypeError as e:
    print(type(e).__name__)
