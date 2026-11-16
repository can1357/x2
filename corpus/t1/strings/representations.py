# tier: 1
# features: strings, str
# expect: stdout
s = "é😀\n\t\'\""
print(str(s), repr(s), ascii(s))
print(str(None), str(True), repr(""))
