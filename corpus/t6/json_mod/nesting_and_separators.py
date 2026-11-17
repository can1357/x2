# tier: 6
# features: json
# expect: stdout
import json
deep = []
cur = deep
for _ in range(50):
    nxt = []
    cur.append(nxt)
    cur = nxt
text = json.dumps(deep)
print(len(text), json.loads(text) == deep)
print(json.dumps({"a": [1, {"b": None}]}, separators=(",", ":")), json.dumps([], indent=4), json.dumps({}, indent=4))
print(json.dumps({"z": 1, "a": {"y": 2, "b": 3}}, sort_keys=True, indent=1))
circular = []
circular.append(circular)
try:
    json.dumps(circular)
except ValueError as error:
    print("ValueError:", error)
print(json.dumps("\ud800"), json.dumps("\U0001f600"), json.dumps("\U0001f600", ensure_ascii=False))
