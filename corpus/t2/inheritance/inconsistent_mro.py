# tier: 2
# features: inheritance, mro
# expect: stdout
class A: pass
class B: pass
class X(A, B): pass
class Y(B, A): pass
try:
    class Z(X, Y): pass
except Exception as e: print(type(e).__name__)
