# tier: 1
# features: control, comparison
# expect: stdout
def mark(x):
    print('mark', x)
    return x
print(mark(1) < mark(2) <= mark(2))
print(mark(3) < mark(2) < mark(9))
