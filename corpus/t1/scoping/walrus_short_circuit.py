# tier: 1
# features: scoping, walrus
# expect: stdout
x = 'old'
print(False and (x := 'new'))
print(x)
print((x := 3) if True else (x := 4))
print(x)
