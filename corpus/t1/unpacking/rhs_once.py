# tier: 1
# features: unpacking, targets
# expect: stdout
def source():
    print('source')
    return [1, 2]
a, b = source()
print(a, b)
