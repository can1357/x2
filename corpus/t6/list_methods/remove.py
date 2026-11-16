# tier: 6
# features: list_methods, list, remove
# expect: stdout
x = [1, True, 2]
print(x.remove(True), x)
try:
    x.remove(9)
except ValueError as e:
    print(type(e).__name__)
