# tier: 6
# features: str_methods, str, split
# expect: stdout
for n in [-1, 0, 1, 2]:
    print("  a  b  ".split(None, n))
    print("::a::::b::".split("::", n))
try:
    "x".split("")
except ValueError as e:
    print(type(e).__name__)
