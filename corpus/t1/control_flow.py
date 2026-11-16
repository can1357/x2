# tier: 1
# features: loops, control-flow, else-clauses
# expect: stdout
for i in range(5):
    if i == 3:
        break
else:
    print("not reached")
print("broke at", i)
for i in range(3):
    pass
else:
    print("for-else ran, i =", i)
n = 0
while n < 10:
    n += 3
    if n == 6:
        continue
    print("n", n)
else:
    print("while-else, n =", n)
for _ in []:
    print("never")
else:
    print("empty loop else")
i = 0
while True:
    i += 1
    if i > 4:
        break
print(i, "done" if i else "zero", 0 or "default", 3 and 4, [] or {} or 0)
for a, (b, c) in [(1, (2, 3)), (4, (5, 6))]:
    print(a + b + c, end=" ")
print()
first, *rest = range(5)
*init, last = "abc"
print(first, rest, init, last)
for i in range(10, 0, -3):
    print(i, end=",")
print()
print(list(range(0)), list(range(-3)), list(range(5, 0, -2)), range(10)[3:7:2])
