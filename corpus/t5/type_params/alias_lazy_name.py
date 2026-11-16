# tier: 5
# features: type_params, pep695, pep696
# expect: stdout
type Alias = Later
print(Alias.__name__)
class Later: pass
print(Alias.__value__ is Later)
