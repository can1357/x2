# tier: 1
# features: strings, str
# expect: stdout
s = "é😀"
print(s + "中", 3 * s, s * 0, s * -3)
print("" + s, s + "")
