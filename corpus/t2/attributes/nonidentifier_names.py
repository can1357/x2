# tier: 2
# features: attributes, getattr
# expect: stdout
class C: pass
c = C(); setattr(c, 'a-b', 2); setattr(c, '雪', 3)
print(getattr(c, 'a-b'), getattr(c, '雪'), vars(c))
delattr(c, 'a-b'); print(hasattr(c, 'a-b'))
