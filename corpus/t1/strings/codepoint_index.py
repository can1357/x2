# tier: 1
# features: strings, str
# expect: stdout
s = "aé😀中"
print(len(s), s[0], s[1], s[2], s[-1], s[-3])
