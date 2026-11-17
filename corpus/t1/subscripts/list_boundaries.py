# tier: 1
# features: lists, indexing, errors
# expect: stdout
data = [10, 20, 30]
for i in [0, 2, -1, -3, 3, -4, 2**63, -2**63]:
    try:
        print(i, data[i])
    except IndexError as error:
        print(i, "IndexError:", error)
for i in [3, -4]:
    try:
        data[i] = 0
    except IndexError as error:
        print("store", i, "IndexError:", error)
    try:
        del data[i]
    except IndexError as error:
        print("del", i, "IndexError:", error)
data[-1] = 99
del data[0]
print(data)
try:
    [][0]
except IndexError as error:
    print("IndexError:", error)
try:
    data["0"]
except TypeError as error:
    print("TypeError:", error)
