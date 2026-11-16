# tier: 6
# features: str_methods, str, zfill
# expect: stdout
for s in ["", "+12", "-12", "±12", "12345"]:
    print(repr(s.zfill(4)), repr(s.zfill(-1)))
