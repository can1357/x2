# tier: 2
# features: attributes, getattr
# expect: stdout
class C: pass
for f in [lambda: getattr(C(), 1), lambda: setattr(C(), 1, 2), lambda: hasattr(C(), 1), lambda: delattr(C(), 1)]:
    try: f()
    except Exception as e: print(type(e).__name__)
