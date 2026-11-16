# tier: 1
# features: tuples, tuple
# expect: stdout
a = (1, "é")
print(a + (3,), a * 2, a * 0, a * -2, 2 * a)
