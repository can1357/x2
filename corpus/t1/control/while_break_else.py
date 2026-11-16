# tier: 1
# features: control, while, break
# expect: stdout
x = 3
while x:
    x -= 1
    if x == 1:
        break
else:
    print('bad')
print(x)
