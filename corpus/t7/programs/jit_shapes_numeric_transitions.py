# tier: 7
# features: jit, loops, int, float
# expect: stdout
# Loop variables that change representation mid-loop: small int -> big int (past the
# immediate range and 2**63), int -> float, and back.
value = 1
for i in range(400):
    value = value * 3 + 1
print(value % 1000000007, value.bit_length())

near = 2**46 - 300
crossings = 0
for i in range(600):
    near += 1
    if near == 2**46:
        crossings += 1
print(near, crossings, near - 2**46)

neg = -(2**46) + 300
for i in range(600):
    neg -= 1
print(neg, neg + 2**46)

big = 2**63 - 500
for i in range(1000):
    big += 1
print(big, big - 2**63)

mixed = 0
for i in range(3000):
    if i == 1500:
        mixed = float(mixed)
    mixed += i
print(mixed, type(mixed).__name__)

alt = 0
for i in range(2000):
    alt = alt + (i if i % 2 else i / 2)
print(alt)

shrink = 2**200
steps = 0
while shrink > 1000:
    shrink //= 3
    steps += 1
print(shrink, steps)
fact = 1
for i in range(1, 400):
    fact *= i
print(fact % 1000000009, len(str(fact)))
