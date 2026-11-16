# tier: 2
# features: descriptors, property
# expect: stdout
class C:
    x = property(lambda self: 1)
try: del C().x
except Exception as e: print(type(e).__name__)
