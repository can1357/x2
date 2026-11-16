# tier: 1
# features: strings, str
# expect: stdout
print("abab".removeprefix("ab"), "abab".removesuffix("ab"))
print("abc".removeprefix(""), "abc".removesuffix(""), "abc".removeprefix("x"))
