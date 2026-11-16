# tier: 6
# features: json
# expect: stdout
import json
x = {'z': [1, True, None], 'a': 'é😀'}
print(json.dumps(x, sort_keys=True, separators=(',', ':')))
print(json.dumps(x, ensure_ascii=False, sort_keys=True, indent=2))
