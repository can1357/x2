# tier: 1
# features: strings, str, fstring, format
# expect: stdout
s = "é😀"
print(f"{s!s}|{s!r}|{s!a}")
x = 12
print(f"{x=}", f"{x = :04d}", f"{s=!a}")
