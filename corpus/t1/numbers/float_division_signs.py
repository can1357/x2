# tier: 1
# features: numbers, float
# expect: stdout
for a in (-13.5, 0.0, 13.5):
    for b in (-5.0, 5.0):
        print(a, b, a // b, a % b, divmod(a, b))
