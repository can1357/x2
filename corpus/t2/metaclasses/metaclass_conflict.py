# tier: 2
# features: metaclasses, metaclass
# expect: stdout
class M(type): pass
class N(type): pass
class A(metaclass=M): pass
class B(metaclass=N): pass
try:
    class C(A, B): pass
except Exception as e: print(type(e).__name__)
