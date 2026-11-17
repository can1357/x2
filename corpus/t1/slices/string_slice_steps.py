# tier: 1
# features: strings, slicing
# expect: stdout
s = "0123456789"
print(s[::-1], s[1::3], s[-1:-4:-1], s[5:2], s[:-11], s[11:], s[::-4])
u = "αβγδε"
print(u[::2], u[-2:], u[4::-2])
print("".join(reversed(s)) == s[::-1], s[slice(None, None, 2)])
print(s[1:9][::2][::-1])
for start in [-20, -5, 0, 5, 20]:
    print(start, repr(s[start:start + 3]))
