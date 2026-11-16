# tier: 1
# features: numbers, int
# expect: stdout
for a in (-13, 0, 13):
    for b in (-5, 5):
        print(a, b, a // b, a % b, divmod(a, b))
