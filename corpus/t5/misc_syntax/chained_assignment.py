# tier: 5
# features: misc_syntax, syntax
# expect: stdout
class C:
 def __setattr__(self, name, value): print('set', name, value)
def value():
 print('rhs')
 return 7
c = C()
c.a = c.b = value()
