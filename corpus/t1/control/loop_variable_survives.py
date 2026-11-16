# tier: 1
# features: control, for, pass
# expect: stdout
for x in [4, 8]:
    pass
print(x)
for x in []:
    pass
print(x)
