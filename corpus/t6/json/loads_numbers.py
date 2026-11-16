# tier: 6
# features: json
# expect: stdout
import json
for s in ['0', '-0', '2.5', '1e3', '18446744073709551617', '-2E-2']:
    x = json.loads(s)
    print(x, type(x).__name__)
print(json.loads('[1,2.5]', parse_int=lambda s: 'i'+s, parse_float=lambda s: 'f'+s))
