# tier: 1
# features: int, arithmetic, floordiv, modulo
# expect: stdout
for a in (7, -7, 0, 1, -1):
    for b in (2, -2, 3, -3):
        print(a, b, a // b, a % b, divmod(a, b) == (a // b, a % b))
print(10**30 // 7, 10**30 % 7, -(10**30) // 7, -(10**30) % 7)
print(5 // -1, -5 // 1, (-2**46) // -1)
for bad in (0, 0.0):
    try:
        print(1 // bad)
    except ZeroDivisionError as e:
        print("ZeroDivisionError:", e)
    try:
        print(1 % bad)
    except ZeroDivisionError as e:
        print("ZeroDivisionError:", e)
