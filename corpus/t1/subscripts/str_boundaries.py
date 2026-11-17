# tier: 1
# features: strings, indexing, errors
# expect: stdout
s = "héllo"
for i in [0, 1, -1, 4, 5, -6, 2**70]:
    try:
        print(i, s[i])
    except IndexError as error:
        print(i, "IndexError:", error)
try:
    s[0] = "H"
except TypeError as error:
    print("TypeError:", error)
try:
    del s[0]
except TypeError as error:
    print("TypeError:", error)
try:
    s[1.0]
except TypeError as error:
    print("TypeError:", error)
print(s[-5], "𝄞x"[0], len("𝄞x"), "abc"[True])
try:
    ""[0]
except IndexError as error:
    print("IndexError:", error)
