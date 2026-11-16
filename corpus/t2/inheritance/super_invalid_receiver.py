# tier: 2
# features: inheritance, mro, super
# expect: stdout
class A: pass
try: super(A, object())
except Exception as e: print(type(e).__name__)
