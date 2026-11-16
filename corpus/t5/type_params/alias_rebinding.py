# tier: 5
# features: type_params, pep695, pep696
# expect: stdout
target = int
type Alias = target
target = str
print(Alias.__value__ is str)
target = float
print(Alias.__value__ is str)
