# tier: 1
# features: strings, str
# expect: stdout
s = "Straße İΣς ﬃ"
print(s.lower(), s.upper(), s.casefold(), s.swapcase())
print("hELLO wORLD".capitalize(), "they're here".title())
