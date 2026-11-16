# tier: 4
# features: iterators
# expect: stdout
for args in [([1], [2, 3]), ([1, 2], [3]), ([], [])]:
    x = zip(*args, strict=True)
    try: print(list(x))
    except Exception as e: print(type(e).__name__)
    print(list(x))
