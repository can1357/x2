# tier: 1
# features: strings, str, fstring, format
# expect: stdout
x = 1.23456
w = 9
p = 3
print(f"{x:{w}.{p}f}")
print(f"{42:{'0'}{6}d}", f"{{{x:.1f}}}")
