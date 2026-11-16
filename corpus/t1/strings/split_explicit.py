# tier: 1
# features: strings, str
# expect: stdout
print("a,,b,".split(","), "".split(","))
print("a,b,c".split(",", 1), "a,b,c".rsplit(",", 1))
