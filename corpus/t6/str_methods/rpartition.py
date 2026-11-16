# tier: 6
# features: str_methods, str, rpartition
# expect: stdout
for s in ["a::b::c", "abc", "", "::"]:
    print(s.rpartition("::"))
try:
    "x".rpartition("")
except ValueError as e:
    print(type(e).__name__)
