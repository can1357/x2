# tier: 6
# features: json
# expect: stdout
import json
s = '{"a":1,"a":2,"b":3}'
print(json.loads(s))
print(json.loads(s, object_pairs_hook=lambda pairs: pairs))
print(json.loads('{"x":1}', object_hook=lambda d: list(d.items())))
