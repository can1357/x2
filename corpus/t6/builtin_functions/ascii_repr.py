# tier: 6
# features: builtin_functions, builtins, ascii_repr, print, ascii, repr
# expect: stdout
for x in ["é😀\n", ["猫"], {"é": 1}]:
    print(ascii(x), repr(x))
