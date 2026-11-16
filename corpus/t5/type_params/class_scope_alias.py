# tier: 5
# features: type_params, pep695, pep696
# expect: stdout
class C:
 item = int
 type Alias = list[item]
print(C.Alias.__value__)
