# tier: 6
# features: json
# expect: stdout
import json
values = [0, -0.0, 1e16, 1.5, 2**64, -2**63, 1e-7, 123456789.125, [], {}, "", "\u00e9", True, None]
for value in values:
    text = json.dumps(value)
    print(text, json.loads(text) == value, type(json.loads(text)).__name__)
print(json.dumps(float("nan")), json.loads("NaN") != json.loads("NaN"), json.loads("-Infinity"))
print(json.loads("1" * 30), json.loads("[1.0e+2, 1E-2, -0]"))
