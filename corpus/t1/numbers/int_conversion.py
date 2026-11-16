# tier: 1
# features: numbers, int, str
# expect: stdout
for s in ("  -123  ", "+0", "١٢", "1_000"):
    print(int(s))
print(int("0xff", 0), int("0b101", 0), int("ff", 16))
print(int(-3.9), int(3.9), int(True))
