# tier: 1
# features: numbers, int, bool
# expect: stdout
a = []
print(1 < 2 < 3, 1 < 0 < a, 3 > 2 == 2)
print(0 == False < 1 == True)
