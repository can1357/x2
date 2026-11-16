# tier: 6
# features: list_methods, list, index
# expect: stdout
x = [0, 1, 0, 1]
print(x.index(1, -2, 99))
try:
    x.index(0, 3)
except ValueError as e:
    print(type(e).__name__)
