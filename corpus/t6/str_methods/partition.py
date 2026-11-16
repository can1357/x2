# tier: 6
# features: str_methods, str, partition
# expect: stdout
for s in ["a::b::c", "abc", "", "::"]:
    print(s.partition("::"))
try:
    "x".partition("")
except ValueError as e:
    print(type(e).__name__)
