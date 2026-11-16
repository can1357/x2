# tier: 2
# features: descriptors, descriptor
# expect: stdout
def f(*args): return len(args)
class C: method = staticmethod(f)
print(C.method(), C().method(), C.method is f)
