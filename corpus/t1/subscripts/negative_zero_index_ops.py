# tier: 1
# features: lists, indexing
# expect: stdout
data = list(range(5))
print(data.pop(-1), data.pop(0), data)
data.insert(-1, "a")
data.insert(-100, "first")
data.insert(100, "last")
print(data)
try:
    data.pop(10)
except IndexError as error:
    print("IndexError:", error)
try:
    [].pop()
except IndexError as error:
    print("IndexError:", error)
print(data.index("a"), data.index(3, -3))
try:
    data.index("a", 4)
except ValueError as error:
    print("ValueError:", error)
