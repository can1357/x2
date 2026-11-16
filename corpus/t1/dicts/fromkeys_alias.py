# tier: 1
# features: dicts, dict
# expect: stdout
d = dict.fromkeys("aba", [])
d["a"].append(1)
print(d, list(d))
print(dict.fromkeys([], 9))
