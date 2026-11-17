# tier: 7
# features: jit, loops, str
# expect: stdout
# String building in hot loops: concatenation, join, f-strings, slicing, ord/chr.
s = ""
for i in range(2000):
    s += chr(97 + i % 26)
print(len(s), s[:30], s.count("z"))

parts = []
for i in range(1500):
    parts.append(f"{i:04x}")
joined = "-".join(parts)
print(len(joined), joined[:24], joined[-9:])

checksum = 0
for ch in joined:
    checksum = (checksum * 131 + ord(ch)) % 1000000007
print(checksum)

words = []
for i in range(800):
    word = s[i:i + 5]
    if word.startswith(("ab", "mn")):
        words.append(word.upper())
print(len(words), words[:4])

uni = ""
for i in range(400):
    uni += "\u00e9" if i % 3 else "\U0001f600"
print(len(uni), uni.count("\U0001f600"), len(uni.encode()))

b = bytearray()
for i in range(1200):
    b += bytes([i % 256])
print(len(b), sum(b), b[250:254])
rev = 0
for i in range(600):
    rev += len(str(i)[::-1].lstrip("0"))
print(rev)
