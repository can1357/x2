# tier: 6
# features: list_methods, list, clear
# expect: stdout
x = [1, 2]
y = x
print(x.clear(), y)
print(x.clear())
