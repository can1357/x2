# tier: 6
# features: str_methods, str, replace
# expect: stdout
for n in [-1, 0, 1, 8]:
    print("aaa".replace("aa", "X", n))
    print("ab".replace("", "-", n))
