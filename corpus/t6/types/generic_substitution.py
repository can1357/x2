# tier: 6
# features: types
# expect: stdout
from types import GenericAlias
x = GenericAlias(dict, (str, list[int]))
print(x.__parameters__, x.__args__, x == dict[str, list[int]])
print(x({'a': [1]}))
