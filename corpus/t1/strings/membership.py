# tier: 1
# features: strings, str
# expect: stdout
s = "aé😀a"
print("" in s, "é😀" in s, "😀é" not in s, "a" in "")
