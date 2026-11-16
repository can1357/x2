# tier: 6
# features: str_methods, str, rsplit
# expect: stdout
for n in [-1, 0, 1, 2]:
    print("  a  b  ".rsplit(None, n))
    print("::a::::b::".rsplit("::", n))
try:
    "x".rsplit("")
except ValueError as e:
    print(type(e).__name__)
