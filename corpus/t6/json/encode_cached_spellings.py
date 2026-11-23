# tier: 6
# features: json
# expect: stdout
import json

# Encoding: plain and escaped keys and strings, repeated so cached answers are reused.
rows = [{"name": "plain", "quote\"d": "a\\b", "tab\tkey": "\u00e9", "ctl\x7f": "\x7f"}] * 3
print(json.dumps(rows))
print(json.dumps(rows, ensure_ascii=False))
print(json.dumps({"k": ["x", "y\n", "z"]}, separators=(",", ":")))

# Floats around the notation cutoffs, repeated past the spelling cache's sets.
values = [1e-5, 1e-4, 1e15, 1e16, -0.0, 0.0, 5e-324, 1.7976931348623157e308, -1.5e-7,
          123.456, -65.61361699999998, 2.5e100, 1.25e16, 0.1, 1 / 3]
print(json.dumps(values * 3))
print(json.dumps([i * 0.37 for i in range(200)])[:200])
print([repr(v) for v in values])
print(json.dumps([0, -1, 7, 10, 99, 100, -101, 2**62, -2**63, 2**64]))
