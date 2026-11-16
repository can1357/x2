# tier: 1
# features: strings, str
# expect: stdout
s = "ababa"
print(s.find("ba"), s.rfind("ba"), s.count("aba"))
print(s.find("", 6), s.count(""), s.startswith("", 6))
print(s.endswith(("ba", "x")), s.startswith("ba", 1, 3))
