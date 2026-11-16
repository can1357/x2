# tier: 2
# features: metaclasses, metaclass
# expect: stdout
ns = {'x': 1}
C = type('C', (), ns); ns['x'] = 2
print(C.x, ns['x'])
