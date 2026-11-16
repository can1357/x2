# tier: 4
# features: iterators
# expect: stdout
for value in [(1, 2), 'é𝄞', range(3, -2, -2), bytes([0, 255])]:
    x = iter(value)
    print(iter(x) is x, list(x), list(x))
