# tier: 6
# features: json
# expect: stdout
import json
data = {"b": [1, 2.5, None, True], "a": {"nested": "é\n\u2028"}, "c": float("inf")}
print(json.dumps(data))
print(json.dumps(data, sort_keys=True, ensure_ascii=False, indent=2, separators=(",", ": ")))
try:
    json.dumps(data, allow_nan=False)
except ValueError as error:
    print("ValueError:", error)
for bad in [{1j: 1}, {(1, 2): 3}, [object.__new__(type("X", (), {}))]]:
    try:
        json.dumps(bad)
    except TypeError as error:
        print("TypeError:", str(error).split(" at 0x")[0])
print(json.dumps({1: 2, 1.5: 3, True: 4, None: 5}), json.dumps({"a": 1}, skipkeys=True, indent=0))
print(json.dumps([1, [2, [3]]], indent="--"), json.dumps("\x00\x1f\""))
