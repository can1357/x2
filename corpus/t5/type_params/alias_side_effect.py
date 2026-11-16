# tier: 5
# features: type_params, pep695, pep696
# expect: stdout
def value():
 print('evaluate')
 return int
type Alias = value()
print('defined')
print(Alias.__value__ is int)
print(Alias.__value__ is int)
