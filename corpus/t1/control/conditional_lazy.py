# tier: 1
# features: control, conditional
# expect: stdout
def mark(x):
    print('mark', x)
    return x
print(mark('yes') if mark(1) else mark('no'))
print(mark('yes') if mark(0) else mark('no'))
