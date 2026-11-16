# tier: 5
# features: type_params, pep695, pep696
# expect: stdout
type Alias = Missing
try: print(Alias.__value__)
except NameError as e: print(type(e).__name__)
Missing = str
print(Alias.__value__ is str)
