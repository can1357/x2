# tier: 1
# features: numbers, float, int
# expect: stdout
for x in (-2.5, -1.5, -0.5, 0.5, 1.5, 2.5):
    print(round(x), round(x, 0), type(round(x)).__name__)
print(round(2.675, 2), round(125, -1), round(135, -1))
