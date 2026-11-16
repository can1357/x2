# tier: 6
# features: json
# expect: stdout
import json
for s in ['"a\\nb\\tc"', '"\\u00e9\\ud83d\\ude00"', '"\\\\\\\"/"']:
    print(repr(json.loads(s)))
print(json.dumps('\b\f\n\r\t"\\'))
