# tier: 6
# features: str_methods, str, format
# expect: stdout
print("{0!r:>8}:{x:.2f}:{{}}".format("é", x=1.25))
try:
    "{} {0}".format(1)
except ValueError as e:
    print(type(e).__name__)
