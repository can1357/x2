# tier: 2
# features: inheritance, mro
# expect: stdout
class A: pass
class B(A): pass
try: A.__bases__ = (B,)
except Exception as e: print(type(e).__name__)
print(issubclass(B, A))
