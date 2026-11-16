# tier: 1
# features: strings, str
# expect: stdout
print("a:b:c".partition(":"), "a:b:c".rpartition(":"))
print("abc".partition(":"), "abc".rpartition(":"))
