# tier: 1
# features: strings, str
# expect: stdout
s = "xyabxy"
print(s.strip("xy"), s.lstrip("xy"), s.rstrip("xy"))
print("  a 	".strip(), "xy".strip(""))
