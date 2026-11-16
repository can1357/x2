# tier: 1
# features: strings, str
# expect: stdout
print("aaaa".replace("aa", "b"), "aaaa".replace("aa", "b", 1))
print("ab".replace("", "-"), "ab".replace("", "-", 2))
