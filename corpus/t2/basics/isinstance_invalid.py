# tier: 2
# features: basics
# expect: stdout
for f, x in [(isinstance, 1), (issubclass, int)]:
    try: f(x, 3)
    except Exception as e: print(type(e).__name__)
