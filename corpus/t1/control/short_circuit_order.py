# tier: 1
# features: control, short_circuit
# expect: stdout
def mark(x):
    print(x)
    return x
print(mark(0) and mark(1))
print(mark(2) or mark(3))
print(mark(1) and mark(2) or mark(3))
