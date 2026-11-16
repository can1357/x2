# tier: 6
# features: json
# expect: stdout
import json
x = {'a': [None, True, False, {'é': [1, -2, 3.5]}], 'empty': {}}
s = json.dumps(x, ensure_ascii=False)
print(json.loads(s) == x)
print(json.loads('  [ {}, [], null ]  '))
