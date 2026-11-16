# tier: 5
# features: decorators, decoration_order
# expect: stdout
def a(cls):
 print('a', cls.value)
 cls.value += 'a'
 return cls
def b(cls):
 print('b', cls.value)
 cls.value += 'b'
 return cls
@a
@b
class C: value = ''
print(C.value)
