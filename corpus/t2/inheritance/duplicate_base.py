# tier: 2
# features: inheritance, mro
# expect: stdout
class A: pass
try:
    class B(A, A): pass
except Exception as e: print(type(e).__name__)
