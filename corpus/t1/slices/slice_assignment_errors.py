# tier: 1
# features: slicing, lists, errors
# expect: stdout
data = list(range(6))
data[1:3] = "xyz"
print(data)
data[::2] = [0, 0, 0, 0][:len(data[::2])]
print(data)
for value in [[1], [1, 2, 3, 4, 5]]:
    try:
        data[::2] = value
    except ValueError as error:
        print("ValueError:", error)
try:
    data[1:2] = 5
except TypeError as error:
    print("TypeError:", error)
data[3:1] = ["inserted"]
print(data)
data[:] = data
print(data)
del data[::-2]
print(data)
data[len(data):] = [7, 8]
print(data)
