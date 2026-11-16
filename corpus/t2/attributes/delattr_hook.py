# tier: 2
# features: attributes, getattr
# expect: stdout
class C:
    def __delattr__(self, name): print('delete', name); object.__delattr__(self, name)
c = C(); c.x = 1; delattr(c, 'x'); print(vars(c))
try: del c.x
except Exception as e: print(type(e).__name__)
